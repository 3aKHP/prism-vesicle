//! Offline integration & contract tests for provider proxy policy, NO_PROXY bypass,
//! HTTP/HTTPS proxy forwarding, HTTP CONNECT WSS tunneling, 407 terminal handling,
//! and secret redaction.

mod common;
#[path = "common/proxy_fixture.rs"]
mod proxy_fixture;

use std::{collections::HashMap, sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use futures_util::{SinkExt, StreamExt};
use proxy_fixture::ProxyFixture;
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_tungstenite::{accept_async, tungstenite::Message};
use url::Url;
use vesicle_compact::{MessageRole, ModelRef, VesicleMessage};
use vesicle_providers::{
    CancelToken, DirectReason, DiscoveryRequest, ExplicitProxySource, OpenAiResponsesAdapter,
    PROVIDER_NATIVE_CHECKPOINT_KIND, PROVIDER_PROXY_ENV_KEY, ProviderAdapterConfig,
    ProviderErrorKind, ProviderProtocol, ProviderProxyPolicy, ProviderProxyRoute, ProviderRequest,
    ProxyAuth, ProxyDiagnosticRoute, ProxyScheme, ProxySource, ResponsesProfile,
    ResponsesTransport, RetryPolicy, close_provider_session, describe_provider_proxy,
    discover_models, format_provider_proxy_diagnostic, load_provider_proxy_policy,
    matches_no_proxy,
    openai_responses::{
        owner::responses_endpoint_fingerprint,
        websocket::{
            DEFAULT_WS_ROTATE_AFTER, SessionSocketOptions, responses_websocket_session,
            responses_websocket_url,
        },
    },
    proxy_route_fingerprint, resolve_http_route, resolve_websocket_route, validate_proxy_url,
};

fn env_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn explicit_policy(proxy_url: &str) -> ProviderProxyPolicy {
    load_provider_proxy_policy(
        &env_map(&[(PROVIDER_PROXY_ENV_KEY, proxy_url)]),
        &HashMap::new(),
    )
    .expect("valid explicit proxy policy")
}

fn user_message(text: &str) -> VesicleMessage {
    VesicleMessage {
        role: MessageRole::User,
        content: text.to_owned(),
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

#[test]
fn proxy_policy_validation_precedence_no_proxy_and_redaction() {
    // 1. Validation & secret redaction.
    let http_ok = validate_proxy_url("http://proxy.example:8080").unwrap();
    assert_eq!(http_ok.scheme(), ProxyScheme::Http);
    assert!(!http_ok.auth_configured());
    let https_auth = validate_proxy_url("https://u:p@proxy.example:8443").unwrap();
    assert_eq!(https_auth.scheme(), ProxyScheme::Https);
    assert!(https_auth.auth_configured());

    for bad_scheme in ["socks5://u:p@h:1080", "ftp://u:p@h:21", "socks://h"] {
        let err = validate_proxy_url(bad_scheme).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("unsupported_proxy_scheme"));
        assert!(!err.retryable);
        assert!(!err.message.contains("socks"));
    }
    for bad_url in [
        "http://leak-user:leak-pass@bad-host:1/extra-path",
        "http://leak-user@bad-host:1?x=1",
        "http://leak-user@bad-host:1#frag",
        "not-a-url",
    ] {
        let err = validate_proxy_url(bad_url).unwrap_err();
        assert_eq!(err.code.as_deref(), Some("invalid_proxy_config"));
        assert!(!err.retryable);
        for canary in ["leak-user", "leak-pass", "bad-host"] {
            assert!(!err.message.contains(canary));
        }
    }

    // 2. Precedence: user-file > process-vesicle > standard env (lowercase > uppercase) > direct.
    let p_uf = load_provider_proxy_policy(
        &env_map(&[(PROVIDER_PROXY_ENV_KEY, "http://uf:8080")]),
        &env_map(&[
            (PROVIDER_PROXY_ENV_KEY, "http://pv:8080"),
            ("HTTPS_PROXY", "http://std:8080"),
        ]),
    )
    .unwrap();
    assert!(matches!(
        p_uf,
        ProviderProxyPolicy::Explicit {
            source: ExplicitProxySource::UserFile,
            ..
        }
    ));

    let p_pv = load_provider_proxy_policy(
        &env_map(&[(PROVIDER_PROXY_ENV_KEY, "   ")]),
        &env_map(&[
            (PROVIDER_PROXY_ENV_KEY, "http://pv:8080"),
            ("HTTPS_PROXY", "http://std:8080"),
        ]),
    )
    .unwrap();
    assert!(matches!(
        p_pv,
        ProviderProxyPolicy::Explicit {
            source: ExplicitProxySource::ProcessVesicle,
            ..
        }
    ));

    let p_env = load_provider_proxy_policy(
        &env_map(&[(PROVIDER_PROXY_ENV_KEY, "\t ")]),
        &env_map(&[
            ("https_proxy", "http://lowhost:8080"),
            ("HTTPS_PROXY", "http://upphost:8080"),
        ]),
    )
    .unwrap();
    let wss = Url::parse("wss://provider.test/v1/responses").unwrap();
    let https = Url::parse("https://provider.test/v1/responses").unwrap();
    match resolve_websocket_route(&wss, &p_env) {
        ProviderProxyRoute::Proxy {
            secret_url,
            source: ProxySource::ProcessStandard,
            ..
        } => assert!(secret_url.as_transport_url().contains("lowhost")),
        other => panic!("expected lowercase https_proxy route, got {other:?}"),
    }
    assert_eq!(
        resolve_http_route(&https, &p_env),
        resolve_websocket_route(&wss, &p_env)
    );

    // HTTP_PROXY and ALL_PROXY do not apply to secure (https/wss) targets.
    let p_http_only = load_provider_proxy_policy(
        &HashMap::new(),
        &env_map(&[
            ("HTTP_PROXY", "http://plain:8080"),
            ("ALL_PROXY", "http://all:8080"),
        ]),
    )
    .unwrap();
    assert_eq!(
        resolve_websocket_route(&wss, &p_http_only),
        ProviderProxyRoute::Direct {
            reason: DirectReason::None
        }
    );

    // 3. NO_PROXY matching & explicit non-bypass.
    let no_proxy_cases: &[(&str, &str, bool)] = &[
        ("*", "anything.test", true),
        ("provider.test", "provider.test", true),
        ("PROVIDER.TEST", "provider.test", true),
        (".test", "provider.test", true),
        (".test", "test", true),
        ("provider.test", "other.test", false),
        ("*.test", "provider.test", false),
        ("provider.test:443", "provider.test", false),
        ("other.com,provider.test", "provider.test", true),
        ("  provider.test  ", "provider.test", true),
        (":::bad,provider.test", "provider.test", true),
        ("127.0.0.1", "127.0.0.1", true),
        ("::1", "[::1]", true),
    ];
    for (rule, host, expected) in no_proxy_cases {
        assert_eq!(
            matches_no_proxy(rule, host),
            *expected,
            "NO_PROXY={rule:?} host={host}"
        );
    }

    // Explicit Vesicle proxy is NEVER bypassed by terminal NO_PROXY.
    let p_explicit_with_no_proxy = load_provider_proxy_policy(
        &env_map(&[(
            PROVIDER_PROXY_ENV_KEY,
            "http://canary-user:canary-pass@canary-host.example:8099",
        )]),
        &env_map(&[("NO_PROXY", "*")]),
    )
    .unwrap();
    let explicit_route = resolve_websocket_route(&wss, &p_explicit_with_no_proxy);
    assert!(matches!(
        explicit_route,
        ProviderProxyRoute::Proxy {
            auth: ProxyAuth::Basic,
            ..
        }
    ));

    // Inherited NO_PROXY bypasses matching destination & reports bypassed in Doctor diagnostic.
    let p_bypassed = load_provider_proxy_policy(
        &HashMap::new(),
        &env_map(&[
            ("HTTPS_PROXY", "http://std:8080"),
            ("NO_PROXY", ""),
            ("no_proxy", "provider.test"),
        ]),
    )
    .unwrap();
    assert_eq!(
        resolve_http_route(&https, &p_bypassed),
        ProviderProxyRoute::Direct {
            reason: DirectReason::NoProxy
        }
    );
    assert_eq!(
        describe_provider_proxy(&p_bypassed, &https).route,
        ProxyDiagnosticRoute::Bypassed
    );

    // 4. Redaction in Debug, diagnostics, formatted Doctor line, and route fingerprint.
    let diag = describe_provider_proxy(&p_explicit_with_no_proxy, &https);
    let line = format_provider_proxy_diagnostic(&diag);
    let fp = proxy_route_fingerprint(&explicit_route);
    let debug_str = format!("{p_explicit_with_no_proxy:?} {explicit_route:?}");
    assert!(fp.starts_with("sha256:"));
    for canary in ["canary-user", "canary-pass", "canary-host", "8099"] {
        assert!(!line.contains(canary));
        assert!(!fp.contains(canary));
        assert!(!debug_str.contains(canary));
    }
}

#[tokio::test]
async fn https_json_and_sse_route_through_authenticating_connect_proxy() {
    let fixture = ProxyFixture::start().await;
    let mut cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        "https://provider.test/v1",
        "sk-test-secret",
        "gpt-5.6",
    );
    cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    cfg.proxy_policy = Some(explicit_policy(&fixture.proxy_url));
    cfg.tls_ca_pems = vec![fixture.ca_pem.clone()];
    cfg.retry_policy = RetryPolicy {
        max_retries: 0,
        base_delay_ms: 5,
        max_delay_ms: 5,
    };

    let adapter = OpenAiResponsesAdapter::new(cfg).unwrap();
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let messages = vec![user_message("hello via connect")];
    let req = ProviderRequest {
        id: "req-https-proxy",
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

    let json_resp = adapter.complete_async(&req).await.unwrap();
    assert_eq!(json_resp.content, "json-proxied");
    assert_eq!(fixture.observer.connect_count(), 1);
    let first = &fixture.observer.events()[0];
    assert_eq!(first.authority, "provider.test:443");
    assert!(first.auth_present && first.auth_valid);

    let mut deltas = String::new();
    let sse_resp = adapter
        .stream_async(&req, |ev| {
            if let vesicle_agent_loop::provider::ProviderStreamEvent::ContentDelta { delta } = ev {
                deltas.push_str(&delta);
            }
        })
        .await
        .unwrap();
    assert_eq!(sse_resp.content, "sse-proxied");
    assert_eq!(deltas, "sse-proxied");
    assert_eq!(fixture.observer.connect_count(), 2);
}

#[tokio::test]
async fn plain_http_forwarding_and_no_proxy_direct_bypass() {
    let fixture = ProxyFixture::start().await;

    // 1. Plain HTTP forwarding via HTTP_PROXY.
    let http_proxy_policy = load_provider_proxy_policy(
        &HashMap::new(),
        &env_map(&[("HTTP_PROXY", &fixture.proxy_url)]),
    )
    .unwrap();
    let mut proxied_cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        "http://provider-http.test/v1",
        "sk-test",
        "gpt-5.6",
    );
    proxied_cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    proxied_cfg.proxy_policy = Some(http_proxy_policy);
    proxied_cfg.retry_policy.max_retries = 0;

    let adapter = OpenAiResponsesAdapter::new(proxied_cfg).unwrap();
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let messages = vec![user_message("plain proxy")];
    let req = ProviderRequest {
        id: "req-plain-proxy",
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
    assert_eq!(resp.content, "plain-proxied-ok");
    assert_eq!(fixture.observer.plain_forward_count(), 1);

    // 2. NO_PROXY=127.0.0.1 bypasses HTTP_PROXY and hits the local origin DIRECTLY.
    fixture.observer.reset();
    let direct_server = common::MockServer::start(vec![common::MockResponse::json(
        200,
        json!({
            "id": "resp_direct",
            "object": "response",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "direct-bypass-ok" }]
            }],
            "usage": { "input_tokens": 3, "output_tokens": 1, "total_tokens": 4 }
        }),
    )])
    .await;

    let bypass_policy = load_provider_proxy_policy(
        &HashMap::new(),
        &env_map(&[
            ("HTTP_PROXY", &fixture.bad_auth_proxy_url),
            ("NO_PROXY", "127.0.0.1"),
        ]),
    )
    .unwrap();
    let mut direct_cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        format!("{}/v1", direct_server.base_url),
        "sk-test",
        "gpt-5.6",
    );
    direct_cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    direct_cfg.proxy_policy = Some(bypass_policy);
    direct_cfg.retry_policy.max_retries = 0;

    let direct_adapter = OpenAiResponsesAdapter::new(direct_cfg).unwrap();
    let direct_resp = direct_adapter.complete_async(&req).await.unwrap();
    assert_eq!(direct_resp.content, "direct-bypass-ok");
    assert_eq!(fixture.observer.connect_count(), 0);
    assert_eq!(fixture.observer.plain_forward_count(), 0);
    assert_eq!(direct_server.captured().len(), 1);
}

#[tokio::test]
async fn https_proxy_407_is_terminal_and_unreachable_proxy_is_redacted() {
    let fixture = ProxyFixture::start().await;

    // 1. Proxy 407 on HTTPS CONNECT is terminal: exactly 1 CONNECT, zero retries.
    let mut bad_cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        "https://provider.test/v1",
        "sk-test",
        "gpt-5.6",
    );
    bad_cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    bad_cfg.proxy_policy = Some(explicit_policy(&fixture.bad_auth_proxy_url));
    bad_cfg.tls_ca_pems = vec![fixture.ca_pem.clone()];
    bad_cfg.retry_policy = RetryPolicy {
        max_retries: 5,
        base_delay_ms: 5,
        max_delay_ms: 5,
    };

    let adapter = OpenAiResponsesAdapter::new(bad_cfg).unwrap();
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let messages = vec![user_message("should 407")];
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

    let err = adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::HttpError);
    assert_eq!(err.status, Some(407));
    assert_eq!(err.code.as_deref(), Some("proxy_authentication_required"));
    assert!(!err.retryable);
    assert_eq!(fixture.observer.connect_count(), 1);
    assert!(!err.message.contains("bad-user"));
    assert!(!err.message.contains("bad-pass"));

    // 2. Unreachable proxy retries across OpenAI Responses' 5 transport retries (6 attempts)
    //    and fully redacts proxy host/port/credentials.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let mut dead_cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        "https://provider.test/v1",
        "sk-test",
        "gpt-5.6",
    );
    dead_cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    dead_cfg.proxy_policy = Some(explicit_policy(&format!(
        "http://secret-u:secret-p@127.0.0.1:{dead_port}"
    )));
    dead_cfg.retry_policy = RetryPolicy {
        max_retries: 5,
        base_delay_ms: 5,
        max_delay_ms: 5,
    };

    let dead_adapter = OpenAiResponsesAdapter::new(dead_cfg).unwrap();
    let dead_err = dead_adapter.complete_async(&req).await.unwrap_err();
    assert_eq!(dead_err.code.as_deref(), Some("proxy_connect_failed"));
    assert_eq!(dead_err.attempts, Some(6));
    for canary in ["secret-u", "secret-p", "127.0.0.1", &dead_port.to_string()] {
        assert!(!dead_err.message.contains(canary));
    }
}

#[tokio::test]
async fn wss_connect_tunnel_reuses_socket_and_handles_407_terminally() {
    let fixture = ProxyFixture::start().await;
    let session_id = "wss-proxy-connect-reuse";
    close_provider_session(session_id);

    // 1. WSS through authenticating HTTP CONNECT proxy completes prewarm + generate
    //    and reuses the single tunneled socket across turns (1 CONNECT total).
    let mut cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        "https://ws-provider.test/v1",
        "sk-wss-secret",
        "gpt-5.6",
    );
    cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    cfg.responses_transport = Some(ResponsesTransport::WebSocket);
    cfg.session_id = Some(session_id.into());
    cfg.proxy_policy = Some(explicit_policy(&fixture.proxy_url));
    cfg.tls_ca_pems = vec![fixture.ca_pem.clone()];
    cfg.websocket_request_timeout = Duration::from_secs(5);

    let adapter = OpenAiResponsesAdapter::new(cfg).unwrap();
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let turn1_msgs = vec![user_message("turn 1")];
    let req1 = ProviderRequest {
        id: "wss-1",
        model: &model,
        system: &[],
        messages: &turn1_msgs,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let resp1 = adapter.stream_async(&req1, |_| {}).await.unwrap();
    assert_eq!(resp1.content, "wss-proxied-2");
    assert_eq!(fixture.observer.connect_count(), 1);
    assert_eq!(
        fixture.observer.events()[0].authority,
        "ws-provider.test:443"
    );

    // Turn 2 with previous assistant state reuses the SAME tunneled socket (still 1 CONNECT!).
    let turn2_msgs = vec![
        user_message("turn 1"),
        VesicleMessage {
            role: MessageRole::Assistant,
            content: resp1.content.clone(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: Vec::new(),
            provider_state: resp1.provider_state.clone(),
            web_search: None,
            images: None,
        },
        user_message("turn 2"),
    ];
    let req2 = ProviderRequest {
        id: "wss-2",
        model: &model,
        system: &[],
        messages: &turn2_msgs,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let resp2 = adapter.stream_async(&req2, |_| {}).await.unwrap();
    assert_eq!(resp2.content, "wss-proxied-3");
    assert_eq!(fixture.observer.connect_count(), 1);
    close_provider_session(session_id);

    // 2. WSS proxy 407 is terminal: 1 CONNECT, zero WS retries, zero HTTP fallback,
    //    even when a native checkpoint is present in messages.
    fixture.observer.reset();
    let bad_session = "wss-proxy-407-terminal";
    close_provider_session(bad_session);
    let mut bad_cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        "https://ws-provider.test/v1",
        "sk-wss-secret",
        "gpt-5.6",
    );
    bad_cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    bad_cfg.responses_transport = Some(ResponsesTransport::WebSocket);
    bad_cfg.session_id = Some(bad_session.into());
    bad_cfg.proxy_policy = Some(explicit_policy(&fixture.bad_auth_proxy_url));
    bad_cfg.tls_ca_pems = vec![fixture.ca_pem.clone()];
    bad_cfg.websocket_request_timeout = Duration::from_secs(5);

    let fp = responses_endpoint_fingerprint("https://ws-provider.test/v1").unwrap();
    let native_ckpt = VesicleMessage {
        role: MessageRole::User,
        content: String::new(),
        kind: Some(PROVIDER_NATIVE_CHECKPOINT_KIND.into()),
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: Some(json!({
            "version": 1,
            "protocol": "openai-responses",
            "providerId": "openai",
            "model": "gpt-5.6",
            "endpointFingerprint": fp,
            "payload": {
                "version": 1,
                "profile": "openai-public",
                "compactedInput": [{ "type": "compaction", "encrypted_content": "enc_tok" }]
            }
        })),
        web_search: None,
        images: None,
    };
    let bad_msgs = vec![native_ckpt, user_message("after checkpoint")];
    let bad_req = ProviderRequest {
        id: "wss-407",
        model: &model,
        system: &[],
        messages: &bad_msgs,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let bad_adapter = OpenAiResponsesAdapter::new(bad_cfg)
        .unwrap()
        .with_stream_retry_backoff(5, 5);
    let err = bad_adapter
        .stream_async(&bad_req, |_| {})
        .await
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::HttpError);
    assert_eq!(err.status, Some(407));
    assert_eq!(err.code.as_deref(), Some("proxy_authentication_required"));
    assert!(!err.retryable);
    assert_eq!(fixture.observer.connect_count(), 1);
    close_provider_session(bad_session);

    // 3. Plain ws:// through HTTP CONNECT proxy never bypasses the proxy.
    let plain_ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let plain_ws_addr = plain_ws_listener.local_addr().unwrap();
    let plain_ws_task = tokio::spawn(async move {
        if let Ok((stream, _)) = plain_ws_listener.accept().await
            && let Ok(mut ws) = accept_async(stream).await
            && let Some(Ok(Message::Text(_))) = ws.next().await
        {
            let _ = ws
                .send(Message::Text(
                    json!({
                        "type": "response.completed",
                        "response": {
                            "id": "resp_plain_ws",
                            "object": "response",
                            "status": "completed",
                            "output": []
                        }
                    })
                    .to_string()
                    .into(),
                ))
                .await;
        }
    });

    let plain_proxy = ProxyFixture::start_with_target(Some(plain_ws_addr)).await;
    let plain_session_id = "ws-plain-connect-test";
    close_provider_session(plain_session_id);
    let plain_route = resolve_websocket_route(
        &Url::parse(&responses_websocket_url("http://ws-plain.test/v1").unwrap()).unwrap(),
        &explicit_policy(&plain_proxy.proxy_url),
    );
    let session = responses_websocket_session(SessionSocketOptions {
        session_id: plain_session_id.into(),
        owner: "plain-owner".into(),
        base_url: "http://ws-plain.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: plain_route
            .secret_url()
            .map(|s| s.as_transport_url().to_owned()),
        proxy_fingerprint: Some(proxy_route_fingerprint(&plain_route)),
        tls_ca_pems: Vec::new(),
    });
    let frames = session
        .request(&json!({ "type": "response.create" }), None, None, &[])
        .await
        .unwrap();
    assert_eq!(frames.len(), 1);
    assert!(frames[0].contains("resp_plain_ws"));
    assert_eq!(plain_proxy.observer.connect_count(), 1);
    assert_eq!(
        plain_proxy.observer.events()[0].authority,
        "ws-plain.test:80"
    );

    close_provider_session(plain_session_id);
    let _ = plain_ws_task.await;
    // Verify route fingerprint replacement keeps sessions isolated on route change.
    let route_a = resolve_websocket_route(
        &Url::parse("wss://ws-provider.test/v1/responses").unwrap(),
        &explicit_policy("http://a:8080"),
    );
    let route_b = resolve_websocket_route(
        &Url::parse("wss://ws-provider.test/v1/responses").unwrap(),
        &explicit_policy("http://b:8080"),
    );
    let s1 = responses_websocket_session(SessionSocketOptions {
        session_id: "ws-fp-swap".into(),
        owner: "o".into(),
        base_url: "https://ws-provider.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: route_a
            .secret_url()
            .map(|s| s.as_transport_url().to_owned()),
        proxy_fingerprint: Some(proxy_route_fingerprint(&route_a)),
        tls_ca_pems: Vec::new(),
    });
    let s2 = responses_websocket_session(SessionSocketOptions {
        session_id: "ws-fp-swap".into(),
        owner: "o".into(),
        base_url: "https://ws-provider.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: route_b
            .secret_url()
            .map(|s| s.as_transport_url().to_owned()),
        proxy_fingerprint: Some(proxy_route_fingerprint(&route_b)),
        tls_ca_pems: Vec::new(),
    });
    assert!(!Arc::ptr_eq(&s1, &s2));
    close_provider_session("ws-fp-swap");
}

#[tokio::test]
async fn ws_connect_timeout_cancel_percent_auth_oversized_header_and_https_proxy_fail_fast() {
    // 1. Stalled CONNECT proxy (accepts TCP, never responds) triggers request_timeout
    //    and mid-handshake CancelToken cancellation cleanly.
    let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stall_port = stall_listener.local_addr().unwrap().port();
    let stall_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = stall_listener.accept().await {
            held.push(sock);
            if held.len() >= 2 {
                tokio::time::sleep(Duration::from_secs(5)).await;
                break;
            }
        }
    });

    let stall_proxy = format!("http://127.0.0.1:{stall_port}");
    let sid_timeout = "ws-connect-stall-timeout";
    close_provider_session(sid_timeout);
    let session_timeout = responses_websocket_session(SessionSocketOptions {
        session_id: sid_timeout.into(),
        owner: "o".into(),
        base_url: "https://ws-provider.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_millis(80),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: Some(stall_proxy.clone()),
        proxy_fingerprint: Some("sha256:stall-t".into()),
        tls_ca_pems: Vec::new(),
    });
    let timeout_err = session_timeout
        .request(&json!({ "type": "response.create" }), None, None, &[])
        .await
        .unwrap_err();
    assert_eq!(timeout_err.code.as_deref(), Some("proxy_connect_failed"));
    assert!(!timeout_err.message.contains(&stall_port.to_string()));
    close_provider_session(sid_timeout);

    let sid_cancel = "ws-connect-stall-cancel";
    close_provider_session(sid_cancel);
    let session_cancel = responses_websocket_session(SessionSocketOptions {
        session_id: sid_cancel.into(),
        owner: "o".into(),
        base_url: "https://ws-provider.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: Some(stall_proxy),
        proxy_fingerprint: Some("sha256:stall-c".into()),
        tls_ca_pems: Vec::new(),
    });
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });
    let cancel_err = session_cancel
        .request(
            &json!({ "type": "response.create" }),
            Some(&cancel),
            None,
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(cancel_err.kind, ProviderErrorKind::Cancelled);
    close_provider_session(sid_cancel);
    stall_task.abort();

    // 2. Percent-encoded Basic auth userinfo (`user%40:p%3Ass` -> `user@:p:ss`)
    //    is decoded before Base64 encoding in Proxy-Authorization.
    let auth_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let auth_port = auth_listener.local_addr().unwrap().port();
    let captured_auth = Arc::new(std::sync::Mutex::new(None::<String>));
    let captured_auth_c = captured_auth.clone();
    let auth_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = auth_listener.accept().await {
            let mut buf = vec![0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            let req_text = String::from_utf8_lossy(&buf[..n]);
            for line in req_text.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("proxy-authorization")
                {
                    *captured_auth_c.lock().unwrap() = Some(v.trim().to_owned());
                }
            }
            let _ = sock
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
        }
    });
    let sid_auth = "ws-percent-auth";
    close_provider_session(sid_auth);
    let session_auth = responses_websocket_session(SessionSocketOptions {
        session_id: sid_auth.into(),
        owner: "o".into(),
        base_url: "https://ws-provider.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: Some(format!("http://user%40:p%3Ass@127.0.0.1:{auth_port}")),
        proxy_fingerprint: Some("sha256:pct-auth".into()),
        tls_ca_pems: Vec::new(),
    });
    let auth_err = session_auth
        .request(&json!({ "type": "response.create" }), None, None, &[])
        .await
        .unwrap_err();
    assert_eq!(
        auth_err.code.as_deref(),
        Some("proxy_authentication_required")
    );
    let _ = auth_task.await;
    let expected_header = format!("Basic {}", BASE64_STANDARD.encode(b"user@:p:ss"));
    assert_eq!(
        captured_auth.lock().unwrap().as_deref(),
        Some(expected_header.as_str())
    );
    close_provider_session(sid_auth);

    // 3. Oversized (>16 KiB) CONNECT response headers are rejected cleanly.
    let big_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let big_port = big_listener.local_addr().unwrap().port();
    let big_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = big_listener.accept().await {
            let mut req_buf = [0u8; 512];
            let _ = sock.read(&mut req_buf).await;
            let mut big = b"HTTP/1.1 200 Connection Established\r\nX-Pad: ".to_vec();
            big.resize(18 * 1024, b'A');
            big.extend_from_slice(b"\r\n\r\n");
            let _ = sock.write_all(&big).await;
        }
    });
    let sid_big = "ws-connect-oversized";
    close_provider_session(sid_big);
    let session_big = responses_websocket_session(SessionSocketOptions {
        session_id: sid_big.into(),
        owner: "o".into(),
        base_url: "https://ws-provider.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: Some(format!("http://127.0.0.1:{big_port}")),
        proxy_fingerprint: Some("sha256:big".into()),
        tls_ca_pems: Vec::new(),
    });
    let big_err = session_big
        .request(&json!({ "type": "response.create" }), None, None, &[])
        .await
        .unwrap_err();
    assert_eq!(big_err.code.as_deref(), Some("proxy_connect_failed"));
    close_provider_session(sid_big);
    let _ = big_task.await;

    // 4. https:// proxy on WS transport fails fast non-retryably (0 retries burned).
    let sid_https_proxy = "ws-https-proxy-fail-fast";
    close_provider_session(sid_https_proxy);
    let session_https_proxy = responses_websocket_session(SessionSocketOptions {
        session_id: sid_https_proxy.into(),
        owner: "o".into(),
        base_url: "https://ws-provider.test/v1".into(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: Some("https://u:p@proxy.example:8443".into()),
        proxy_fingerprint: Some("sha256:https-proxy".into()),
        tls_ca_pems: Vec::new(),
    });
    let https_err = session_https_proxy
        .request(&json!({ "type": "response.create" }), None, None, &[])
        .await
        .unwrap_err();
    assert_eq!(https_err.code.as_deref(), Some("proxy_connect_failed"));
    assert!(!https_err.retryable);
    assert!(!https_err.message.contains("proxy.example"));
    close_provider_session(sid_https_proxy);
}

#[tokio::test]
async fn discovery_through_proxy_handles_407_terminally_and_redacts_unreachable() {
    let fixture = ProxyFixture::start().await;

    // 1. Proxy 407 on discovery returns terminal proxy_authentication_required.
    let mut req_407 = DiscoveryRequest::new(
        ProviderProtocol::OpenAiResponses,
        "https://provider.test/v1",
        "sk-discover-secret",
    );
    req_407.proxy_policy = Some(explicit_policy(&fixture.bad_auth_proxy_url));
    req_407.tls_ca_pems = vec![fixture.ca_pem.clone()];
    let debug_str = format!("{req_407:?}");
    assert!(debug_str.contains("proxy_configured: true"));
    assert!(!debug_str.contains("bad-user"));
    assert!(!debug_str.contains("sk-discover-secret"));

    let err_407 = discover_models(&req_407).await.unwrap_err();
    assert_eq!(err_407.status, Some(407));
    assert_eq!(
        err_407.code.as_deref(),
        Some("proxy_authentication_required")
    );
    assert!(!err_407.retryable);
    assert_eq!(fixture.observer.connect_count(), 1);

    // 2. Unreachable proxy on discovery returns proxy_connect_failed without leaking proxy URL.
    let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);
    let mut req_dead = DiscoveryRequest::new(
        ProviderProtocol::OpenAiResponses,
        "https://provider.test/v1",
        "sk-discover-secret",
    );
    req_dead.proxy_policy = Some(explicit_policy(&format!(
        "http://disc-u:disc-p@127.0.0.1:{dead_port}"
    )));
    let err_dead = discover_models(&req_dead).await.unwrap_err();
    assert_eq!(err_dead.code.as_deref(), Some("proxy_connect_failed"));
    for canary in ["disc-u", "disc-p", "127.0.0.1", &dead_port.to_string()] {
        assert!(!err_dead.message.contains(canary));
    }
}
