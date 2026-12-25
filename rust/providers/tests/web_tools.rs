//! Offline integration tests for all 5 Tavily host tools (`web_search`, `web_fetch`,
//! `web_map`, `web_crawl`, `web_research`), timeout/cancel & API-key redaction,
//! missing-key hiding, and built-in web search mutual exclusion matching
//! `tests/integration/tools/web-tools.test.ts` and `tests/unit/core/web-search-surface.test.ts`.

mod common;

use std::time::Duration;

use common::{MockResponse, MockServer};
use serde_json::{Value, json};
use vesicle_compact::ToolCall;
use vesicle_providers::{
    CancelToken, ProviderProtocol, ResponsesProfile, WebSearchConfigView, WebToolEvent,
    WebToolExecutionOptions, clear_session_web_search_override, effective_web_search_enabled,
    engine_allows_builtin_web_search, execute_web_tool, resolve_web_search_surface,
    set_session_web_search_override, tavily_tool_definitions, web_search_supported,
};

fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.to_string(),
    }
}

#[tokio::test]
async fn all_five_tavily_tools_execute_against_loopback_server_with_exact_wire_shapes() {
    let server = MockServer::start(vec![
        // 1. web_search -> POST /search
        MockResponse::json(
            200,
            json!({
                "results": [{
                    "title": "State Space",
                    "url": "https://example.com/a",
                    "content": "A concise result snippet.",
                    "score": 0.92,
                    "published_date": "2026-01-02"
                }]
            }),
        ),
        // 2. web_fetch -> POST /extract
        MockResponse::json(
            200,
            json!({
                "results": [{
                    "url": "https://example.com/source",
                    "raw_content": "0123456789abcdef"
                }],
                "failed_results": []
            }),
        ),
        // 3. web_map -> POST /map
        MockResponse::json(
            200,
            json!({
                "results": [
                    "https://docs.example.com/guide/a",
                    "https://docs.example.com/guide/b"
                ]
            }),
        ),
        // 4. web_crawl -> POST /crawl
        MockResponse::json(
            200,
            json!({
                "results": [
                    { "url": "https://docs.example.com/a", "raw_content": "0123456789" },
                    { "url": "https://docs.example.com/b", "raw_content": "abcdef" }
                ]
            }),
        ),
        // 5. web_research -> POST /research, GET /research/research-1 (202), GET (completed)
        MockResponse::json(
            201,
            json!({ "request_id": "research-1", "status": "pending" }),
        ),
        MockResponse::json(
            202,
            json!({ "request_id": "research-1", "status": "in_progress" }),
        ),
        MockResponse::json(
            200,
            json!({
                "request_id": "research-1",
                "status": "completed",
                "content": "0123456789abcdef",
                "sources": [{ "title": "Source", "url": "https://example.com/source" }]
            }),
        ),
    ])
    .await;

    let options = WebToolExecutionOptions {
        api_key: Some("tvly-test-key"),
        base_url: &server.base_url,
        research_poll_interval: Duration::from_millis(5),
        ..WebToolExecutionOptions::default()
    };

    // 1. web_search
    let search_res = execute_web_tool(
        &call(
            "call-1",
            "web_search",
            json!({
                "query": "Prism Engine state space",
                "maxResults": 50,
                "searchDepth": "advanced",
                "timeRange": "month",
                "startDate": "2026-01-01",
                "endDate": "2026-02-01",
                "allowedDomains": ["https://example.com/docs/path", " tavily.com "],
                "blockedDomains": ["spam.example/path"]
            }),
        ),
        &options,
    )
    .await;
    assert!(search_res.ok, "search failed: {}", search_res.content);
    assert_eq!(
        search_res.web_event,
        Some(WebToolEvent::WebSearch {
            provider: "tavily".into(),
            query: "Prism Engine state space".into(),
            result_count: 1,
            urls: vec!["https://example.com/a".into()],
        })
    );
    let search_json: Value = serde_json::from_str(&search_res.content).unwrap();
    assert_eq!(search_json["results"][0]["title"], "State Space");
    assert_eq!(
        search_json["results"][0]["snippet"],
        "A concise result snippet."
    );
    assert_eq!(search_json["results"][0]["publishedAt"], "2026-01-02");

    // 2. web_fetch
    let fetch_res = execute_web_tool(
        &call(
            "call-2",
            "web_fetch",
            json!({
                "url": "https://example.com/source",
                "maxChars": 12,
                "extractDepth": "advanced",
                "format": "text",
                "query": "state space"
            }),
        ),
        &options,
    )
    .await;
    assert!(fetch_res.ok, "fetch failed: {}", fetch_res.content);
    assert_eq!(
        fetch_res.web_event,
        Some(WebToolEvent::WebFetch {
            provider: "tavily".into(),
            urls: vec!["https://example.com/source".into()],
            chars: 12,
            truncated: true,
        })
    );
    let fetch_json: Value = serde_json::from_str(&fetch_res.content).unwrap();
    assert_eq!(fetch_json["results"][0]["content"], "0123456789a…");

    // 3. web_map
    let map_res = execute_web_tool(
        &call(
            "call-3",
            "web_map",
            json!({
                "url": "https://docs.example.com",
                "maxDepth": 5,
                "maxBreadth": 999,
                "limit": 999,
                "allowedDomains": ["^docs\\.example\\.com$"],
                "allowedPaths": ["/guide/.*"],
                "allowExternal": true
            }),
        ),
        &options,
    )
    .await;
    assert!(map_res.ok, "map failed: {}", map_res.content);
    assert_eq!(
        map_res.web_event,
        Some(WebToolEvent::WebMap {
            provider: "tavily".into(),
            url: "https://docs.example.com/".into(),
            result_count: 2,
            urls: vec![
                "https://docs.example.com/guide/a".into(),
                "https://docs.example.com/guide/b".into(),
            ],
        })
    );

    // 4. web_crawl
    let crawl_res = execute_web_tool(
        &call(
            "call-4",
            "web_crawl",
            json!({ "url": "https://docs.example.com", "maxChars": 8 }),
        ),
        &options,
    )
    .await;
    assert!(crawl_res.ok, "crawl failed: {}", crawl_res.content);
    assert_eq!(
        crawl_res.web_event,
        Some(WebToolEvent::WebCrawl {
            provider: "tavily".into(),
            url: "https://docs.example.com/".into(),
            page_count: 1,
            urls: vec!["https://docs.example.com/a".into()],
            chars: 8,
            truncated: true,
        })
    );

    // 5. web_research (POST + 202 poll + completed)
    let research_res = execute_web_tool(
        &call(
            "call-5",
            "web_research",
            json!({
                "input": "Compare Prism and Vesicle",
                "model": "pro",
                "outputLength": "short",
                "includeDomains": ["example.com"],
                "excludeDomains": ["spam.example"],
                "maxChars": 12,
                "timeoutSeconds": 5
            }),
        ),
        &options,
    )
    .await;
    assert!(research_res.ok, "research failed: {}", research_res.content);
    assert_eq!(
        research_res.web_event,
        Some(WebToolEvent::WebResearch {
            provider: "tavily".into(),
            input: "Compare Prism and Vesicle".into(),
            request_id: "research-1".into(),
            source_count: 1,
            urls: vec!["https://example.com/source".into()],
            chars: 12,
            truncated: true,
        })
    );
    let research_json: Value = serde_json::from_str(&research_res.content).unwrap();
    assert_eq!(research_json["report"], "0123456789a…");

    // Verify wire paths, auth headers, and bounded parameters on the server side.
    let captured = server.captured();
    assert_eq!(captured.len(), 7);
    for req in &captured {
        assert_eq!(req.header("authorization"), Some("Bearer tvly-test-key"));
    }
    assert_eq!(captured[0].path, "/search");
    assert_eq!(
        captured[0].json_body(),
        json!({
            "query": "Prism Engine state space",
            "search_depth": "advanced",
            "max_results": 10,
            "topic": "general",
            "include_answer": false,
            "include_raw_content": false,
            "include_images": false,
            "include_image_descriptions": false,
            "include_favicon": false,
            "time_range": "month",
            "start_date": "2026-01-01",
            "end_date": "2026-02-01",
            "include_domains": ["example.com", "tavily.com"],
            "exclude_domains": ["spam.example"]
        })
    );
    assert_eq!(captured[1].path, "/extract");
    assert_eq!(
        captured[1].json_body(),
        json!({
            "urls": ["https://example.com/source"],
            "extract_depth": "advanced",
            "include_images": false,
            "include_favicon": false,
            "format": "text",
            "include_usage": false,
            "query": "state space"
        })
    );
    assert_eq!(captured[2].path, "/map");
    assert_eq!(
        captured[2].json_body(),
        json!({
            "url": "https://docs.example.com/",
            "max_depth": 3,
            "max_breadth": 50,
            "limit": 100,
            "allow_external": true,
            "select_domains": ["^docs\\.example\\.com$"],
            "select_paths": ["/guide/.*"],
            "include_usage": false
        })
    );
    assert_eq!(captured[3].path, "/crawl");
    assert_eq!(captured[3].json_body()["max_breadth"], 10);
    assert_eq!(captured[3].json_body()["limit"], 10);
    assert_eq!(captured[4].path, "/research");
    assert_eq!(captured[5].path, "/research/research-1");
    assert_eq!(captured[6].path, "/research/research-1");
}

#[tokio::test]
async fn tavily_validation_missing_key_redaction_timeout_and_cancel() {
    let server = MockServer::start(vec![
        // 1. Error echoing the secret API key -> must be scrubbed.
        MockResponse::json(
            401,
            json!({
                "detail": "Invalid token tvly-super-secret-999 and Authorization: Bearer tvly-super-secret-999"
            }),
        ),
        // 2. Hanging request interrupted by CancelToken.
        MockResponse::Hang {
            delay: Duration::from_secs(5),
        },
        // 3. Hanging request hitting short HTTP timeout.
        MockResponse::Hang {
            delay: Duration::from_secs(5),
        },
    ])
    .await;

    // Missing API key fails without hitting network.
    let missing = execute_web_tool(
        &call("c-missing", "web_search", json!({ "query": "hello" })),
        &WebToolExecutionOptions {
            base_url: &server.base_url,
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!missing.ok);
    assert!(missing.content.contains("TAVILY_API_KEY"));
    assert_eq!(server.captured().len(), 0);

    // Non-HTTP URL rejected before network I/O.
    let bad_url = execute_web_tool(
        &call(
            "c-bad-url",
            "web_fetch",
            json!({ "url": "file:///etc/passwd" }),
        ),
        &WebToolExecutionOptions {
            api_key: Some("tvly-super-secret-999"),
            base_url: &server.base_url,
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!bad_url.ok);
    assert!(bad_url.content.contains("http:// or https://"));
    assert_eq!(server.captured().len(), 0);

    // HTTP 401 echoing API key is redacted cleanly.
    let redacted = execute_web_tool(
        &call("c-redact", "web_search", json!({ "query": "test" })),
        &WebToolExecutionOptions {
            api_key: Some("tvly-super-secret-999"),
            base_url: &server.base_url,
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!redacted.ok);
    assert!(!redacted.content.contains("tvly-super-secret-999"));
    assert!(redacted.content.contains("[REDACTED]"));

    // Mid-flight CancelToken aborts promptly with cancelled = true.
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel_trigger.cancel();
    });
    let cancelled = execute_web_tool(
        &call("c-cancel", "web_search", json!({ "query": "slow" })),
        &WebToolExecutionOptions {
            api_key: Some("tvly-super-secret-999"),
            base_url: &server.base_url,
            cancel: Some(&cancel),
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!cancelled.ok);
    assert!(cancelled.cancelled);

    // Request timeout triggers cleanly without leaking key.
    let timed_out = execute_web_tool(
        &call("c-timeout", "web_search", json!({ "query": "timeout" })),
        &WebToolExecutionOptions {
            api_key: Some("tvly-super-secret-999"),
            base_url: &server.base_url,
            request_timeout: Duration::from_millis(80),
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!timed_out.ok);
    assert!(!timed_out.cancelled);
    assert!(timed_out.content.contains("timed out"));
    assert!(!timed_out.content.contains("tvly-super-secret-999"));
}

#[test]
fn builtin_web_search_state_and_tavily_mutual_exclusion_matrix() {
    // 5 canonical Tavily schemas exist with exact names.
    let defs = tavily_tool_definitions();
    let schema_names: Vec<&str> = defs.iter().map(|d| d.name()).collect();
    assert_eq!(
        schema_names,
        vec![
            "web_search",
            "web_fetch",
            "web_map",
            "web_crawl",
            "web_research"
        ]
    );

    // 1. Protocol/profile + capability admission matrix.
    let gemini_capable = WebSearchConfigView {
        protocol: ProviderProtocol::GeminiGenerateContent,
        responses_profile: None,
        builtin_web_search_capable: true,
        web_search_default: false,
    };
    let gemini_default_on = WebSearchConfigView {
        web_search_default: true,
        ..gemini_capable
    };
    let gemini_incapable = WebSearchConfigView {
        builtin_web_search_capable: false,
        web_search_default: true,
        ..gemini_capable
    };
    assert!(web_search_supported(&gemini_capable));
    assert!(!web_search_supported(&gemini_incapable));
    assert!(!web_search_supported(&WebSearchConfigView {
        protocol: ProviderProtocol::OpenAiChatCompatible,
        responses_profile: None,
        builtin_web_search_capable: true,
        web_search_default: true,
    }));
    assert!(!web_search_supported(&WebSearchConfigView {
        protocol: ProviderProtocol::OpenAiResponses,
        responses_profile: Some(ResponsesProfile::CodexHttpRelay),
        builtin_web_search_capable: true,
        web_search_default: true,
    }));
    assert!(web_search_supported(&WebSearchConfigView {
        protocol: ProviderProtocol::OpenAiResponses,
        responses_profile: Some(ResponsesProfile::OpenAiPublic),
        builtin_web_search_capable: true,
        web_search_default: false,
    }));
    assert!(web_search_supported(&WebSearchConfigView {
        protocol: ProviderProtocol::OpenAiResponses,
        responses_profile: Some(ResponsesProfile::DeepSeekSubset20260819),
        builtin_web_search_capable: true,
        web_search_default: false,
    }));
    assert!(!web_search_supported(&WebSearchConfigView {
        protocol: ProviderProtocol::OpenAiResponses,
        responses_profile: Some(ResponsesProfile::DeepSeekSubset20260731),
        builtin_web_search_capable: true,
        web_search_default: true,
    }));

    // 2. Session override precedence & isolation.
    clear_session_web_search_override("ws-s1");
    clear_session_web_search_override("ws-s2");
    clear_session_web_search_override("ws-s3");
    assert!(!effective_web_search_enabled(&gemini_capable, "ws-s1"));
    assert!(effective_web_search_enabled(&gemini_default_on, "ws-s1"));
    assert!(!effective_web_search_enabled(&gemini_incapable, "ws-s1"));

    set_session_web_search_override("ws-s1", true);
    assert!(effective_web_search_enabled(&gemini_capable, "ws-s1"));
    assert!(!effective_web_search_enabled(&gemini_capable, "ws-s2"));

    set_session_web_search_override("ws-s2", false);
    assert!(!effective_web_search_enabled(&gemini_default_on, "ws-s2"));
    clear_session_web_search_override("ws-s2");
    assert!(effective_web_search_enabled(&gemini_default_on, "ws-s2"));

    set_session_web_search_override("ws-s3", true);
    assert!(!effective_web_search_enabled(&gemini_incapable, "ws-s3"));

    // 3. Engine + Tavily key + mutual exclusion matrix.
    let etl_tools: Vec<String> = vec![
        "read_file",
        "web_search",
        "web_fetch",
        "web_map",
        "web_crawl",
        "web_research",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let stage_tools: Vec<String> = Vec::new();
    assert!(engine_allows_builtin_web_search(&etl_tools));
    assert!(!engine_allows_builtin_web_search(&stage_tools));

    // Built-in search ON + Tavily key present -> web_search suppressed; other 4 Tavily tools exposed!
    let surface_on =
        resolve_web_search_surface(&gemini_default_on, "ws-s2", "etl", &etl_tools, true);
    assert!(surface_on.builtin_search_enabled);
    let on_names: Vec<&str> = surface_on.tavily_tools.iter().map(|t| t.name()).collect();
    assert_eq!(
        on_names,
        vec!["web_fetch", "web_map", "web_crawl", "web_research"]
    );

    // Built-in search OFF + Tavily key present -> all 5 Tavily tools exposed!
    let surface_off = resolve_web_search_surface(&gemini_capable, "ws-s2", "etl", &etl_tools, true);
    assert!(!surface_off.builtin_search_enabled);
    let off_names: Vec<&str> = surface_off.tavily_tools.iter().map(|t| t.name()).collect();
    assert_eq!(
        off_names,
        vec![
            "web_search",
            "web_fetch",
            "web_map",
            "web_crawl",
            "web_research"
        ]
    );

    // Missing Tavily key hides ALL 5 Tavily tools (both when built-in search is ON or OFF).
    let surface_no_key_on =
        resolve_web_search_surface(&gemini_default_on, "ws-s2", "etl", &etl_tools, false);
    assert!(surface_no_key_on.builtin_search_enabled);
    assert!(surface_no_key_on.tavily_tools.is_empty());

    let surface_no_key_off =
        resolve_web_search_surface(&gemini_capable, "ws-s2", "etl", &etl_tools, false);
    assert!(!surface_no_key_off.builtin_search_enabled);
    assert!(surface_no_key_off.tavily_tools.is_empty());

    // Stage engine stays strictly tool-less even if someone passes a malformed defaultTools list.
    let surface_stage =
        resolve_web_search_surface(&gemini_default_on, "ws-s2", "stage", &etl_tools, true);
    assert!(!surface_stage.builtin_search_enabled);
    assert!(surface_stage.tavily_tools.is_empty());

    clear_session_web_search_override("ws-s1");
    clear_session_web_search_override("ws-s2");
    clear_session_web_search_override("ws-s3");
}

#[tokio::test]
async fn web_research_deadline_cancel_failed_null_urls_blank_key_shadow_and_no_provider_proxy() {
    use std::collections::HashMap;

    // 1. web_research strict deadline timeout (202 until deadline expires) +
    //    mid-poll CancelToken cancellation + status: "failed" +
    //    web_fetch with {"urls": null, "url": "..."}.
    let server = MockServer::start(vec![
        // Case 1: research deadline timeout (queue 201, poll 202, poll hangs > remaining deadline).
        MockResponse::json(
            201,
            json!({ "request_id": "res-timeout", "status": "pending" }),
        ),
        MockResponse::json(
            202,
            json!({ "request_id": "res-timeout", "status": "in_progress" }),
        ),
        MockResponse::Hang {
            delay: Duration::from_secs(5),
        },
        // Case 2: research mid-poll cancellation (cancels during 2s sleep after first 202).
        MockResponse::json(
            201,
            json!({ "request_id": "res-cancel", "status": "pending" }),
        ),
        MockResponse::json(
            202,
            json!({ "request_id": "res-cancel", "status": "in_progress" }),
        ),
        // Case 3: research status: "failed".
        MockResponse::json(
            201,
            json!({ "request_id": "res-fail", "status": "pending" }),
        ),
        MockResponse::json(200, json!({ "request_id": "res-fail", "status": "failed" })),
        // Case 4: web_fetch with {"urls": null, "url": "..."}.
        MockResponse::json(
            200,
            json!({
                "results": [{
                    "url": "https://example.com/null-urls",
                    "raw_content": "extracted ok"
                }],
                "failed_results": []
            }),
        ),
    ])
    .await;

    // Case 1: strict total_timeout caps hanging poll cleanly.
    let started = std::time::Instant::now();
    let timed_out = execute_web_tool(
        &call("r-to", "web_research", json!({ "input": "slow task" })),
        &WebToolExecutionOptions {
            api_key: Some("tvly-key"),
            base_url: &server.base_url,
            request_timeout: Duration::from_secs(5),
            research_poll_interval: Duration::from_millis(10),
            research_timeout_override: Some(Duration::from_millis(100)),
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!timed_out.ok);
    assert!(!timed_out.cancelled);
    assert!(timed_out.content.contains("timed out"));
    assert!(timed_out.content.contains("res-timeout"));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "research deadline must bound hanging poll"
    );

    // Case 2: mid-poll CancelToken cancels promptly during sleep.
    let cancel = CancelToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        trigger.cancel();
    });
    let cancelled = execute_web_tool(
        &call(
            "r-can",
            "web_research",
            json!({ "input": "cancel mid poll" }),
        ),
        &WebToolExecutionOptions {
            api_key: Some("tvly-key"),
            base_url: &server.base_url,
            research_poll_interval: Duration::from_secs(2),
            research_timeout_override: Some(Duration::from_secs(5)),
            cancel: Some(&cancel),
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!cancelled.ok);
    assert!(cancelled.cancelled);

    // Case 3: status == "failed" reports failure with request_id.
    let failed = execute_web_tool(
        &call("r-fail", "web_research", json!({ "input": "fail task" })),
        &WebToolExecutionOptions {
            api_key: Some("tvly-key"),
            base_url: &server.base_url,
            research_poll_interval: Duration::from_millis(5),
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!failed.ok);
    assert!(failed.content.contains("res-fail"));

    // Case 4: {"urls": null, "url": "..."} falls back cleanly to `url`.
    let null_urls = execute_web_tool(
        &call(
            "f-null",
            "web_fetch",
            json!({ "urls": null, "url": "https://example.com/null-urls" }),
        ),
        &WebToolExecutionOptions {
            api_key: Some("tvly-key"),
            base_url: &server.base_url,
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(
        null_urls.ok,
        "expected fallback to url, got: {}",
        null_urls.content
    );
    let parsed: Value = serde_json::from_str(&null_urls.content).unwrap();
    assert_eq!(parsed["results"][0]["content"], "extracted ok");

    // Case 5: Blank user-file TAVILY_API_KEY shadows process env (matching TS effectiveEnv).
    let mut user_env = HashMap::new();
    user_env.insert("TAVILY_API_KEY".to_owned(), "   ".to_owned());
    let mut proc_env = HashMap::new();
    proc_env.insert(
        "TAVILY_API_KEY".to_owned(),
        "tvly-fallback-ignored".to_owned(),
    );
    // Also set a dead VESICLE_PROVIDER_PROXY in user_env/proc_env — Tavily never inherits it.
    user_env.insert(
        "VESICLE_PROVIDER_PROXY".to_owned(),
        "http://dead:pass@127.0.0.1:9".to_owned(),
    );
    let shadowed = execute_web_tool(
        &call("s-blank", "web_search", json!({ "query": "shadow check" })),
        &WebToolExecutionOptions {
            user_file_env: Some(&user_env),
            process_env: Some(&proc_env),
            base_url: &server.base_url,
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(!shadowed.ok);
    assert!(shadowed.content.contains("TAVILY_API_KEY"));

    // Case 6: Tavily executes directly even when VESICLE_PROVIDER_PROXY / HTTP_PROXY
    //         are set to an unreachable/407 proxy.
    let direct_server = MockServer::start(vec![MockResponse::json(
        200,
        json!({ "results": [{ "title": "Direct", "url": "https://example.com/d", "content": "ok" }] }),
    )])
    .await;
    let mut proxy_env = HashMap::new();
    proxy_env.insert("TAVILY_API_KEY".to_owned(), "tvly-direct".to_owned());
    proxy_env.insert(
        "VESICLE_PROVIDER_PROXY".to_owned(),
        "http://dead:pass@127.0.0.1:9".to_owned(),
    );
    proxy_env.insert(
        "HTTP_PROXY".to_owned(),
        "http://dead:pass@127.0.0.1:9".to_owned(),
    );
    let direct_ok = execute_web_tool(
        &call(
            "s-direct",
            "web_search",
            json!({ "query": "no provider proxy" }),
        ),
        &WebToolExecutionOptions {
            process_env: Some(&proxy_env),
            base_url: &direct_server.base_url,
            ..WebToolExecutionOptions::default()
        },
    )
    .await;
    assert!(
        direct_ok.ok,
        "Tavily must not inherit provider proxy: {}",
        direct_ok.content
    );
    assert_eq!(direct_server.captured().len(), 1);
}
