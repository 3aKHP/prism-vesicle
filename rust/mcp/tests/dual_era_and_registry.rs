mod support;

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Map, json};
use support::{
    CustomResponse, MockBehavior, MockEra, MockMcpServer, MockToolOutcome, simple_normal,
};
use tempfile::tempdir;
use vesicle_mcp::{
    McpCancellation, McpConfig, McpConnection, McpExecutionContext, McpFailureKind,
    McpNegotiationMode, McpProtocolEra, McpRegistry, McpRegistryOptions, McpServerConfig,
    McpToolCall,
};

#[tokio::test]
async fn legacy_era_initializes_reuses_session_paginates_and_calls() {
    let server = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Normal {
            tools: vec![
                json!({ "name": "map_url", "description": "Map URLs", "inputSchema": { "type": "object" } }),
                json!({ "name": "fetch_url", "description": "Fetch URL", "inputSchema": { "type": "object", "properties": { "url": { "type": "string" } } } }),
            ],
            page_size: Some(1),
            tool_handler: Arc::new(|name, args| {
                MockToolOutcome::JsonResult(json!({
                    "content": [{ "type": "text", "text": format!("fetched {name} {}", args["url"].as_str().unwrap_or("")) }]
                }))
            }),
        },
    )
    .await;

    let mut cfg = McpServerConfig::minimal("fetch", &server.url);
    cfg.negotiation = McpNegotiationMode::Legacy;
    cfg.headers
        .insert("Authorization".into(), "Bearer secret-token".into());

    let conn = McpConnection::connect(cfg, None)
        .await
        .expect("legacy connect");
    let info = conn.info().await;
    assert_eq!(info.era, McpProtocolEra::Legacy);
    assert_eq!(info.protocol_version, "2025-03-26");

    let tools = conn.list_tools(None).await.expect("paginated tools/list");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["map_url", "fetch_url"]);

    let mut args = Map::new();
    args.insert("url".into(), json!("https://example.test"));
    let res = conn
        .call_tool("fetch_url", args, None)
        .await
        .expect("tools/call");
    assert!(!res.is_error);
    assert_eq!(res.text, vec!["fetched fetch_url https://example.test"]);

    conn.close().await.expect("close");

    let obs = server.observations();
    assert_eq!(obs[0].method, "initialize");
    assert!(!obs[0].headers.contains_key("mcp-session-id"));
    assert!(obs.iter().skip(1).all(|o| {
        o.headers
            .get("mcp-session-id")
            .is_some_and(|v| v == "legacy-session-1")
    }));
    assert!(obs.iter().all(|o| {
        o.headers
            .get("authorization")
            .is_some_and(|v| v == "Bearer secret-token")
    }));
}

#[tokio::test]
async fn modern_era_discovers_without_initialize_or_session_and_sends_modern_headers() {
    let server =
        MockMcpServer::start(MockEra::Modern, simple_normal("compute", "modern result")).await;

    let mut cfg = McpServerConfig::minimal("modern_srv", &server.url);
    cfg.negotiation = McpNegotiationMode::Modern;

    let conn = McpConnection::connect(cfg, None)
        .await
        .expect("modern connect");
    let info = conn.info().await;
    assert_eq!(info.era, McpProtocolEra::Modern);
    assert_eq!(info.protocol_version, "2026-07-28");

    let tools = conn.list_tools(None).await.expect("list tools");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "compute");

    let res = conn
        .call_tool("compute", Map::new(), None)
        .await
        .expect("call tool");
    assert!(!res.is_error);
    assert_eq!(res.text, vec!["modern result compute"]);
    assert_eq!(server.tool_calls(), 1);

    conn.close().await.expect("close");

    let obs = server.observations();
    assert!(obs.iter().any(|o| o.method == "server/discover"));
    assert!(obs.iter().all(|o| o.method != "initialize"));
    assert!(obs.iter().all(|o| o.method != "notifications/initialized"));
    assert!(
        obs.iter()
            .all(|o| !o.headers.contains_key("mcp-session-id"))
    );

    let list_obs = obs
        .iter()
        .find(|o| o.method == "tools/list")
        .expect("tools/list");
    assert_eq!(
        list_obs
            .headers
            .get("mcp-protocol-version")
            .map(String::as_str),
        Some("2026-07-28")
    );
    assert_eq!(
        list_obs.headers.get("mcp-method").map(String::as_str),
        Some("tools/list")
    );
    assert!(list_obs.has_meta_envelope);
}

#[tokio::test]
async fn auto_negotiation_selects_modern_and_falls_back_to_legacy_only_on_method_not_found() {
    let modern_srv = MockMcpServer::start(MockEra::Modern, simple_normal("ping", "modern")).await;
    let mut modern_cfg = McpServerConfig::minimal("auto_modern", &modern_srv.url);
    modern_cfg.negotiation = McpNegotiationMode::Auto;
    let modern_conn = McpConnection::connect(modern_cfg, None)
        .await
        .expect("auto -> modern");
    assert_eq!(modern_conn.info().await.era, McpProtocolEra::Modern);
    assert!(
        modern_srv
            .observations()
            .iter()
            .any(|o| o.method == "server/discover")
    );
    assert!(
        modern_srv
            .observations()
            .iter()
            .all(|o| o.method != "initialize")
    );
    modern_conn.close().await.unwrap();

    let legacy_srv = MockMcpServer::start(MockEra::Legacy, simple_normal("ping", "legacy")).await;
    let mut legacy_cfg = McpServerConfig::minimal("auto_legacy", &legacy_srv.url);
    legacy_cfg.negotiation = McpNegotiationMode::Auto;
    let legacy_conn = McpConnection::connect(legacy_cfg, None)
        .await
        .expect("auto -> legacy");
    assert_eq!(legacy_conn.info().await.era, McpProtocolEra::Legacy);
    let methods: Vec<String> = legacy_srv
        .observations()
        .into_iter()
        .map(|o| o.method)
        .collect();
    assert!(methods.contains(&"server/discover".to_owned()));
    assert!(methods.contains(&"initialize".to_owned()));
    legacy_conn.close().await.unwrap();
}

#[tokio::test]
async fn auto_negotiation_forbids_legacy_fallback_on_auth_or_server_errors() {
    let auth_srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::HttpStatus {
            status: 401,
            body: "Unauthorized".into(),
            headers: vec![],
        },
    )
    .await;
    let mut auth_cfg = McpServerConfig::minimal("auth_fail", &auth_srv.url);
    auth_cfg.negotiation = McpNegotiationMode::Auto;
    let err = McpConnection::connect(auth_cfg, None)
        .await
        .err()
        .expect("401 must fail");
    assert_eq!(err.failure_kind, Some(McpFailureKind::Auth));
    assert_eq!(
        auth_srv.requests(),
        1,
        "must not retry or fall back to initialize"
    );

    let err_srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::HttpStatus {
            status: 503,
            body: "Service Unavailable".into(),
            headers: vec![],
        },
    )
    .await;
    let mut err_cfg = McpServerConfig::minimal("srv_err", &err_srv.url);
    err_cfg.negotiation = McpNegotiationMode::Auto;
    let err = McpConnection::connect(err_cfg, None)
        .await
        .err()
        .expect("503 must fail");
    assert_ne!(err.failure_kind, Some(McpFailureKind::LegacyHandshake));
    assert_eq!(
        err_srv.requests(),
        1,
        "5xx must not fall back to initialize"
    );
}

#[tokio::test]
async fn mixed_era_registry_holds_legacy_and_modern_and_isolates_failures() {
    let legacy =
        MockMcpServer::start(MockEra::Legacy, simple_normal("legacy_tool", "legacy")).await;
    let modern =
        MockMcpServer::start(MockEra::Modern, simple_normal("modern_tool", "modern")).await;
    let broken = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::HttpStatus {
            status: 503,
            body: "down".into(),
            headers: vec![],
        },
    )
    .await;

    let mut old_cfg = McpServerConfig::minimal("old", &legacy.url);
    old_cfg.negotiation = McpNegotiationMode::Legacy;
    let mut new_cfg = McpServerConfig::minimal("new", &modern.url);
    new_cfg.negotiation = McpNegotiationMode::Modern;
    let broken_cfg = McpServerConfig::minimal("broken", &broken.url);

    let config = McpConfig {
        enabled: true,
        path: "mcp.yaml".into(),
        servers: vec![old_cfg, new_cfg, broken_cfg],
    };

    let registry = McpRegistry::from_config(&config, Some("etl"), McpRegistryOptions::default())
        .await
        .expect("mixed registry");

    let mut names: Vec<String> = registry
        .definitions()
        .into_iter()
        .map(|d| d.function.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["mcp_new_modern_tool", "mcp_old_legacy_tool"]);

    let old_st = registry.statuses().iter().find(|s| s.id == "old").unwrap();
    assert!(old_st.connected);
    assert_eq!(old_st.era, Some(McpProtocolEra::Legacy));

    let new_st = registry.statuses().iter().find(|s| s.id == "new").unwrap();
    assert!(new_st.connected);
    assert_eq!(new_st.era, Some(McpProtocolEra::Modern));

    let broken_st = registry
        .statuses()
        .iter()
        .find(|s| s.id == "broken")
        .unwrap();
    assert!(!broken_st.connected);
    assert!(broken_st.failure_kind.is_some());

    let root = tempdir().unwrap();
    let ctx = McpExecutionContext::new(root.path());

    let r1 = registry
        .execute(
            &McpToolCall {
                id: "c1".into(),
                name: "mcp_old_legacy_tool".into(),
                arguments: "{}".into(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(r1.ok);
    assert_eq!(r1.content, "legacy legacy_tool");

    let r2 = registry
        .execute(
            &McpToolCall {
                id: "c2".into(),
                name: "mcp_new_modern_tool".into(),
                arguments: "{}".into(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(r2.ok);
    assert_eq!(r2.content, "modern modern_tool");

    assert_eq!(legacy.tool_calls(), 1);
    assert_eq!(modern.tool_calls(), 1);
    registry.close().await;
}

#[tokio::test]
async fn registry_enforces_engine_scope_and_tool_allow_deny_filters() {
    let srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Normal {
            tools: vec![
                json!({ "name": "add", "description": "Add", "inputSchema": { "type": "object" } }),
                json!({ "name": "echo", "description": "Echo", "inputSchema": { "type": "object" } }),
                json!({ "name": "subtract", "description": "Sub", "inputSchema": { "type": "object" } }),
            ],
            page_size: None,
            tool_handler: Arc::new(|_, _| {
                MockToolOutcome::JsonResult(json!({ "structuredContent": { "sum": 3 } }))
            }),
        },
    )
    .await;

    let mut cfg = McpServerConfig::minimal("math", &srv.url);
    cfg.tool_prefix = Some("math".into());
    cfg.include_tools = vec!["add".into(), "mcp_math_echo".into()];
    cfg.exclude_tools = vec!["echo".into()];
    cfg.enabled_engines = vec!["etl".into()];

    let config = McpConfig {
        enabled: true,
        path: "mcp.yaml".into(),
        servers: vec![cfg],
    };

    let etl = McpRegistry::from_config(&config, Some("etl"), McpRegistryOptions::default())
        .await
        .unwrap();
    let runtime = McpRegistry::from_config(&config, Some("runtime"), McpRegistryOptions::default())
        .await
        .unwrap();

    assert_eq!(etl.definitions().len(), 1);
    assert_eq!(etl.definitions()[0].function.name, "mcp_math_add");
    assert_eq!(etl.definitions()[0].function.description, "[MCP/math] Add");
    assert!(runtime.definitions().is_empty());

    let root = tempdir().unwrap();
    let res = etl
        .execute(
            &McpToolCall {
                id: "c1".into(),
                name: "mcp_math_add".into(),
                arguments: r#"{"a":1,"b":2}"#.into(),
            },
            &McpExecutionContext::new(root.path()),
        )
        .await
        .unwrap();
    assert!(res.ok);
    assert_eq!(res.content, "MCP tool returned structured content.");
    assert_eq!(
        res.mcp_event
            .as_ref()
            .and_then(|e| e.has_structured_content),
        Some(true)
    );

    etl.close().await;
    runtime.close().await;
}

#[tokio::test]
async fn cancellation_and_timeout_bound_slow_calls_without_replay_in_both_eras() {
    for (era, negotiation) in [
        (MockEra::Legacy, McpNegotiationMode::Legacy),
        (MockEra::Modern, McpNegotiationMode::Modern),
    ] {
        let srv = MockMcpServer::start(
            era,
            MockBehavior::Normal {
                tools: vec![json!({ "name": "slow", "inputSchema": { "type": "object" } })],
                page_size: None,
                tool_handler: Arc::new(|_, _| MockToolOutcome::SlowSse),
            },
        )
        .await;

        let mut cfg = McpServerConfig::minimal("slow_srv", &srv.url);
        cfg.negotiation = negotiation;
        cfg.timeout_seconds = 5.0;

        let conn = McpConnection::connect(cfg, None).await.expect("connect");
        let cancel = McpCancellation::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            trigger.cancel();
        });

        let err = conn
            .call_tool("slow", Map::new(), Some(&cancel))
            .await
            .expect_err("cancelled call must return Err");
        assert!(err.cancelled, "expected cancelled error for {era:?}");
        assert_eq!(srv.tool_calls(), 1, "cancelled call must not replay");

        // Post-cancellation continuation works on the same connection.
        let tools = conn.list_tools(None).await.expect("post-cancel list_tools");
        assert_eq!(tools.len(), 1);

        if era == MockEra::Legacy {
            assert!(
                srv.observations()
                    .iter()
                    .any(|o| o.method == "notifications/cancelled"),
                "legacy cancellation must send notifications/cancelled"
            );
        } else {
            // Wait briefly for the loopback server task to observe the closed SSE TCP stream.
            for _ in 0..20 {
                if srv.closed_slow_streams() >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(
                srv.closed_slow_streams(),
                1,
                "modern cancellation must close the in-flight SSE stream"
            );
            assert!(
                srv.observations()
                    .iter()
                    .all(|o| o.method != "notifications/cancelled"),
                "modern cancellation must close SSE stream without notifications/cancelled"
            );
        }
        conn.close().await.unwrap();
    }

    // Timeout enforcement on a stalled call.
    let slow = MockMcpServer::start(
        MockEra::Modern,
        MockBehavior::Normal {
            tools: vec![json!({ "name": "hang", "inputSchema": { "type": "object" } })],
            page_size: None,
            tool_handler: Arc::new(|_, _| MockToolOutcome::SlowSse),
        },
    )
    .await;
    let mut timeout_cfg = McpServerConfig::minimal("timeout_srv", &slow.url);
    timeout_cfg.negotiation = McpNegotiationMode::Modern;
    timeout_cfg.timeout_seconds = 1.0;

    let conn = McpConnection::connect(timeout_cfg, None).await.unwrap();
    let err = conn
        .call_tool("hang", Map::new(), None)
        .await
        .expect_err("timed-out call must fail");
    assert_eq!(err.failure_kind, Some(McpFailureKind::Timeout));
    assert_eq!(slow.tool_calls(), 1);
    conn.close().await.unwrap();
}

#[tokio::test]
async fn stale_session_and_jsonrpc_errors_surface_without_replaying_tool_calls() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = calls.clone();
    let srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Normal {
            tools: vec![
                json!({ "name": "write", "inputSchema": { "type": "object" } }),
                json!({ "name": "boom", "inputSchema": { "type": "object" } }),
            ],
            page_size: None,
            tool_handler: Arc::new(move |name, _| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                if name == "write" {
                    MockToolOutcome::HttpStatus {
                        status: 404,
                        body: "Session expired".into(),
                    }
                } else {
                    MockToolOutcome::JsonRpcError {
                        code: -32602,
                        message: "Invalid tool arguments: missing required field 'x'".into(),
                    }
                }
            }),
        },
    )
    .await;

    let cfg = McpServerConfig::minimal("stale_srv", &srv.url);
    let conn = McpConnection::connect(cfg, None).await.unwrap();

    let err = conn
        .call_tool("write", Map::new(), None)
        .await
        .expect_err("404 stale session must fail");
    assert!(err.message.contains("tools/call was not replayed"));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "tools/call must never replay"
    );

    // Reconnected cleanly after stale session; JSON-RPC error surfaces original message.
    let rpc_err = conn
        .call_tool("boom", Map::new(), None)
        .await
        .expect_err("json-rpc error must fail");
    assert!(
        rpc_err.message.contains("missing required field 'x'"),
        "unexpected message: {}",
        rpc_err.message
    );
    conn.close().await.unwrap();
}

#[tokio::test]
async fn cross_origin_redirect_is_refused_with_redacted_error_while_same_origin_succeeds() {
    for (era, negotiation) in [
        (MockEra::Legacy, McpNegotiationMode::Legacy),
        (MockEra::Modern, McpNegotiationMode::Modern),
    ] {
        // Cross-origin: destination on different loopback port.
        let destination = MockMcpServer::start(era, simple_normal("ping", "dest")).await;
        let redirector = MockMcpServer::start(
            era,
            MockBehavior::Redirect {
                status: 307,
                location: format!("{}/private-path?api_key=synthetic-secret", destination.url),
                target_path: None,
                tools: vec![],
            },
        )
        .await;

        let mut cfg = McpServerConfig::minimal("cross", &redirector.url);
        cfg.negotiation = negotiation;
        cfg.headers
            .insert("X-API-Key".into(), "synthetic-canary".into());
        let err = McpConnection::connect(cfg, None)
            .await
            .err()
            .expect("cross-origin 307 must fail");
        assert_eq!(err.failure_kind, Some(McpFailureKind::Routing));
        assert_eq!(
            err.message,
            "MCP redirect was not followed; configure the intended final endpoint explicitly."
        );
        assert!(!err.message.contains("private-path"));
        assert!(!err.message.contains("synthetic-secret"));
        assert_eq!(
            destination.requests(),
            0,
            "credentials/body must never reach cross-origin destination"
        );

        // Same-origin 307 redirect (/start -> /mcp on same host:port).
        let same_origin = MockMcpServer::start_at_path(
            era,
            "/start",
            MockBehavior::Redirect {
                status: 307,
                location: "/mcp".into(),
                target_path: Some("/mcp".into()),
                tools: vec![json!({ "name": "ping", "inputSchema": { "type": "object" } })],
            },
        )
        .await;
        let mut same_cfg = McpServerConfig::minimal("same", &same_origin.url);
        same_cfg.negotiation = negotiation;
        let conn = McpConnection::connect(same_cfg, None)
            .await
            .expect("same-origin 307 should succeed");
        let res = conn.call_tool("ping", Map::new(), None).await.unwrap();
        assert!(!res.is_error);
        assert_eq!(res.text, vec!["redirected result from ping"]);
        conn.close().await.unwrap();
    }
}

#[tokio::test]
async fn concurrent_tool_calls_preserve_isolated_raw_payloads() {
    let srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Normal {
            tools: vec![
                json!({ "name": "slow_a", "inputSchema": { "type": "object" } }),
                json!({ "name": "fast_b", "inputSchema": { "type": "object" } }),
            ],
            page_size: None,
            tool_handler: Arc::new(|name, _| match name {
                "slow_a" => MockToolOutcome::DelayedJsonResult {
                    delay: Duration::from_millis(80),
                    result: json!({
                        "content": [
                            { "type": "text", "text": "alpha" },
                            { "type": "custom_alpha", "data": "secret-a" }
                        ]
                    }),
                },
                _ => MockToolOutcome::JsonResult(json!({
                    "content": [
                        { "type": "text", "text": "beta" },
                        { "type": "custom_beta", "data": "secret-b" }
                    ]
                })),
            }),
        },
    )
    .await;

    let conn = McpConnection::connect(McpServerConfig::minimal("conc", &srv.url), None)
        .await
        .unwrap();

    let (res_a, res_b) = tokio::join!(
        conn.call_tool("slow_a", Map::new(), None),
        conn.call_tool("fast_b", Map::new(), None),
    );
    let res_a = res_a.expect("slow_a result");
    let res_b = res_b.expect("fast_b result");

    assert_eq!(res_a.text, vec!["alpha"]);
    assert_eq!(res_a.diagnostics.len(), 1);
    assert_eq!(
        res_a.diagnostics[0].declared_type.as_deref(),
        Some("custom_alpha")
    );

    assert_eq!(res_b.text, vec!["beta"]);
    assert_eq!(res_b.diagnostics.len(), 1);
    assert_eq!(
        res_b.diagnostics[0].declared_type.as_deref(),
        Some("custom_beta")
    );

    conn.close().await.unwrap();
}

#[tokio::test]
async fn post_connect_auth_errors_classify_as_auth_and_never_reconnect() {
    let fail_mode = Arc::new(AtomicUsize::new(0));
    let fail_ref = fail_mode.clone();
    let srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Custom(Arc::new(move |req| {
            let method = req["method"].as_str().unwrap_or("");
            let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
            match method {
                "initialize" => CustomResponse::Http {
                    status: 200,
                    headers: vec![
                        ("Content-Type".into(), "application/json".into()),
                        ("Mcp-Session-Id".into(), "auth-session-1".into()),
                    ],
                    body: serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "auth-mock", "version": "1.0" }
                        }
                    }))
                    .unwrap(),
                },
                "notifications/initialized" => CustomResponse::Http {
                    status: 202,
                    headers: vec![],
                    body: vec![],
                },
                "tools/call" => CustomResponse::Http {
                    status: 401,
                    headers: vec![],
                    body: b"Unauthorized".to_vec(),
                },
                "tools/list" => {
                    if fail_ref.load(Ordering::SeqCst) == 0 {
                        CustomResponse::Http {
                            status: 200,
                            headers: vec![("Content-Type".into(), "application/json".into())],
                            body: serde_json::to_vec(&json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "tools": [{ "name": "op", "inputSchema": { "type": "object" } }] }
                            }))
                            .unwrap(),
                        }
                    } else {
                        CustomResponse::Http {
                            status: 403,
                            headers: vec![],
                            body: b"Forbidden".to_vec(),
                        }
                    }
                }
                _ => CustomResponse::Http {
                    status: 400,
                    headers: vec![],
                    body: vec![],
                },
            }
        })),
    )
    .await;

    let conn = McpConnection::connect(McpServerConfig::minimal("auth_post", &srv.url), None)
        .await
        .unwrap();

    // 401 on tools/call -> Auth, no reconnect.
    let call_err = conn
        .call_tool("op", Map::new(), None)
        .await
        .expect_err("401 on tools/call must fail");
    assert_eq!(call_err.failure_kind, Some(McpFailureKind::Auth));

    // 403 on tools/list -> Auth, no reconnect.
    fail_mode.store(1, Ordering::SeqCst);
    let list_err = conn
        .list_tools(None)
        .await
        .expect_err("403 on tools/list must fail");
    assert_eq!(list_err.failure_kind, Some(McpFailureKind::Auth));

    let init_count = srv
        .observations()
        .iter()
        .filter(|o| o.method == "initialize")
        .count();
    assert_eq!(init_count, 1, "401/403 must never trigger a reconnect");
    conn.close().await.unwrap();
}

#[tokio::test]
async fn same_origin_302_redirect_is_refused() {
    let srv = MockMcpServer::start_at_path(
        MockEra::Legacy,
        "/start",
        MockBehavior::Redirect {
            status: 302,
            location: "/mcp".into(),
            target_path: Some("/mcp".into()),
            tools: vec![json!({ "name": "ping", "inputSchema": { "type": "object" } })],
        },
    )
    .await;

    let err = McpConnection::connect(McpServerConfig::minimal("r302", &srv.url), None)
        .await
        .err()
        .expect("302 redirect must be refused");
    assert_eq!(err.failure_kind, Some(McpFailureKind::Routing));
    assert_eq!(srv.requests(), 1);
}

#[tokio::test]
async fn oversized_sse_event_is_rejected_while_split_sse_delimiters_succeed() {
    let srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Normal {
            tools: vec![
                json!({ "name": "oversized_sse", "inputSchema": { "type": "object" } }),
                json!({ "name": "split_sse", "inputSchema": { "type": "object" } }),
            ],
            page_size: None,
            tool_handler: Arc::new(|name, _| match name {
                "oversized_sse" => {
                    // Single SSE event exceeding 512 KiB, terminated by \n\n in the same chunk.
                    let mut huge = b"event: message\ndata: ".to_vec();
                    huge.extend(std::iter::repeat_n(b'x', 600 * 1024));
                    huge.extend_from_slice(b"\n\n");
                    MockToolOutcome::RawSseChunks(vec![huge])
                }
                _ => {
                    // Delimiters \n\n and \r\n\r\n split across separate TCP writes.
                    let payload = r#"{"jsonrpc":"2.0","id":"__REQ_ID__","result":{"content":[{"type":"text","text":"split ok"}]}}"#;
                    MockToolOutcome::RawSseChunks(vec![
                        b": keepalive\r".to_vec(),
                        b"\n\r".to_vec(),
                        b"\nevent: message\n".to_vec(),
                        format!("data: {payload}\n").into_bytes(),
                        b"\n".to_vec(),
                    ])
                }
            }),
        },
    )
    .await;

    let conn = McpConnection::connect(McpServerConfig::minimal("sse_bounds", &srv.url), None)
        .await
        .unwrap();

    let split_ok = conn
        .call_tool("split_sse", Map::new(), None)
        .await
        .expect("split SSE delimiters must succeed");
    assert_eq!(split_ok.text, vec!["split ok"]);

    let huge_err = conn
        .call_tool("oversized_sse", Map::new(), None)
        .await
        .expect_err("oversized SSE event ending in \\n\\n must fail");
    assert!(!huge_err.cancelled);

    conn.close().await.unwrap();
}

#[tokio::test]
async fn auto_negotiation_rejects_negative_discovery_signals_without_legacy_fallback() {
    // 1. Uncorrelated ID on -32601
    let uncorr = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Custom(Arc::new(|_| CustomResponse::Http {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 99999,
                "error": { "code": -32601, "message": "Method not found" }
            }))
            .unwrap(),
        })),
    )
    .await;

    // 2. Null ID on -32601
    let null_id = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Custom(Arc::new(|_| CustomResponse::Http {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32601, "message": "Method not found" }
            }))
            .unwrap(),
        })),
    )
    .await;

    // 3. HTTP 302 carrying -32601 body
    let r302 = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Custom(Arc::new(|req| CustomResponse::Http {
            status: 302,
            headers: vec![
                ("Location".into(), "/other".into()),
                ("Content-Type".into(), "application/json".into()),
            ],
            body: serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "error": { "code": -32601, "message": "Method not found" }
            }))
            .unwrap(),
        })),
    )
    .await;

    // 4. HTTP 200 with correlated -32603 (not METHOD_NOT_FOUND)
    let internal_err = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Custom(Arc::new(|req| CustomResponse::Http {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "error": { "code": -32603, "message": "Internal error" }
            }))
            .unwrap(),
        })),
    )
    .await;

    // 5. Discovery timeout
    let timeout_srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Custom(Arc::new(|_| CustomResponse::Hang)),
    )
    .await;

    for (label, srv) in [
        ("uncorrelated-id", &uncorr),
        ("null-id", &null_id),
        ("http-302", &r302),
        ("rpc-32603", &internal_err),
        ("timeout", &timeout_srv),
    ] {
        let mut cfg = McpServerConfig::minimal(label, &srv.url);
        cfg.negotiation = McpNegotiationMode::Auto;
        cfg.timeout_seconds = 1.0;
        let err = McpConnection::connect(cfg, None)
            .await
            .err()
            .unwrap_or_else(|| panic!("{label}: auto connect must fail"));
        assert!(!err.cancelled);
        assert!(
            srv.observations().iter().all(|o| o.method != "initialize"),
            "{label}: must NOT fall back to legacy initialize"
        );
    }
}
