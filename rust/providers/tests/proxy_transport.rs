//! Offline integration & contract tests for provider proxy policy, NO_PROXY bypass,
//! HTTP/HTTPS proxy forwarding, HTTP CONNECT WSS tunneling, 407 terminal handling,
//! and secret redaction.

mod common;
#[path = "common/proxy_fixture.rs"]
mod proxy_fixture;

use std::{collections::HashMap, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use proxy_fixture::ProxyFixture;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::{accept_async, tungstenite::Message};
use url::Url;
use vesicle_compact::{MessageRole, ModelRef, VesicleMessage};
use vesicle_providers::{
    DirectReason, ExplicitProxySource, OpenAiResponsesAdapter, PROVIDER_NATIVE_CHECKPOINT_KIND,
    PROVIDER_PROXY_ENV_KEY, ProviderAdapterConfig, ProviderErrorKind, ProviderProtocol,
    ProviderProxyPolicy, ProviderProxyRoute, ProviderRequest, ProxyAuth, ProxyDiagnosticRoute,
    ProxyScheme, ProxySource, ResponsesProfile, ResponsesTransport, RetryPolicy,
    close_provider_session, describe_provider_proxy, format_provider_proxy_diagnostic,
    load_provider_proxy_policy, matches_no_proxy,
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

    // 2. Unreachable proxy retries up to max_retries and fully redacts proxy host/port/creds.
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
        max_retries: 2,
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
