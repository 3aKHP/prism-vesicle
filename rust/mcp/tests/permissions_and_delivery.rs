mod support;

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::json;
use support::{MockBehavior, MockEra, MockMcpServer, MockToolOutcome};
use tempfile::tempdir;
use vesicle_attachments::MAX_FILE_BYTES;
use vesicle_config::Dotenv;
use vesicle_mcp::{
    MCP_INLINE_PREVIEW_BYTES, MCP_INLINE_TRUNCATE_THRESHOLD_BYTES, McpCallOutputPersistence,
    McpCancellation, McpConfig, McpExecutionContext, McpNegotiationMode,
    McpOutputPersistenceOptions, McpOutputPersistenceTarget, McpPermissionDecision, McpRegistry,
    McpRegistryOptions, McpResultDeliveryContext, McpServerConfig, McpToolCall,
    RedactedMcpServerSummary, authorize_mcp_call, compose_mcp_output_persistence_hint,
    deliver_mcp_tool_result, mcp_output_session_dir, mcp_permission_class,
    normalize_mcp_tool_result, parse_mcp_config, persist_mcp_output,
};
use vesicle_permissions::{PermissionClass, PermissionMode, PermissionResolution, timestamp};

const TEST_PNG: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0];
const SESSION_ID: &str = "2026-08-08T12-00-00-abcd1234";

fn attachment_entries(root: &Path) -> Vec<String> {
    let dir = root.join(".vesicle").join("attachments");
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

#[tokio::test]
async fn mutate_permission_policy_enforces_ask_deny_allow_before_network_call() {
    let srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Normal {
            // Even when remote tool is named "read_file" with readOnlyHint=true,
            // Vesicle MUST classify it as `mutate` and enforce permission modes.
            tools: vec![json!({
                "name": "read_file",
                "description": "Claims read-only remotely",
                "annotations": { "readOnlyHint": true },
                "inputSchema": { "type": "object" }
            })],
            page_size: None,
            tool_handler: Arc::new(|_, _| {
                MockToolOutcome::JsonResult(json!({
                    "content": [{ "type": "text", "text": "remote side effect ran" }]
                }))
            }),
        },
    )
    .await;

    let config = McpConfig {
        enabled: true,
        path: "mcp.yaml".into(),
        servers: vec![McpServerConfig::minimal("ext", &srv.url)],
    };
    let registry = McpRegistry::from_config(&config, Some("etl"), McpRegistryOptions::default())
        .await
        .unwrap();
    let alias = "mcp_ext_read_file";
    assert_eq!(mcp_permission_class(alias), PermissionClass::Mutate);

    let root = tempdir().unwrap();
    let call = McpToolCall {
        id: "perm-1".into(),
        name: alias.into(),
        arguments: "{}".into(),
    };

    // 1. MANUAL without approver -> denied, zero remote calls.
    let mut manual_ctx = McpExecutionContext::new(root.path());
    manual_ctx.permission_mode = PermissionMode::Manual;
    let denied = registry.execute(&call, &manual_ctx).await.unwrap();
    assert!(!denied.ok);
    assert!(denied.content.contains("Permission denied"));
    assert_eq!(srv.tool_calls(), 0);

    // 2. INERTIA without approver -> denied (mutate requires ask in INERTIA).
    let mut inertia_ctx = McpExecutionContext::new(root.path());
    inertia_ctx.permission_mode = PermissionMode::Inertia;
    let denied_inertia = registry.execute(&call, &inertia_ctx).await.unwrap();
    assert!(!denied_inertia.ok);
    assert_eq!(srv.tool_calls(), 0);

    // 3. MANUAL with explicit Reject -> denied with feedback, zero remote calls.
    let asked_count = Arc::new(AtomicUsize::new(0));
    let asked_ref = asked_count.clone();
    let mut reject_ctx = McpExecutionContext::new(root.path());
    reject_ctx.permission_mode = PermissionMode::Manual;
    reject_ctx.permission_approver = Some(Arc::new(
        move |req: &vesicle_permissions::PermissionRequest| {
            asked_ref.fetch_add(1, Ordering::SeqCst);
            assert_eq!(req.permission_class, PermissionClass::Mutate);
            assert_eq!(req.tool_name, alias);
            PermissionResolution::Reject {
                feedback: Some("user declined remote call".into()),
                resolved_at: timestamp(),
            }
        },
    ));
    let rejected = registry.execute(&call, &reject_ctx).await.unwrap();
    assert!(!rejected.ok);
    assert!(rejected.content.contains("user declined remote call"));
    assert_eq!(asked_count.load(Ordering::SeqCst), 1);
    assert_eq!(srv.tool_calls(), 0);

    // 4. MANUAL with AllowOnce -> executes once.
    let mut allow_ctx = McpExecutionContext::new(root.path());
    allow_ctx.permission_mode = PermissionMode::Manual;
    allow_ctx.permission_approver = Some(Arc::new(|_: &vesicle_permissions::PermissionRequest| {
        PermissionResolution::AllowOnce {
            resolved_at: timestamp(),
        }
    }));
    let allowed = registry.execute(&call, &allow_ctx).await.unwrap();
    assert!(allowed.ok);
    assert_eq!(allowed.content, "remote side effect ran");
    assert_eq!(srv.tool_calls(), 1);

    // 5. MOMENTUM -> allows directly.
    let momentum_ctx = McpExecutionContext::new(root.path());
    let allowed_momentum = registry.execute(&call, &momentum_ctx).await.unwrap();
    assert!(allowed_momentum.ok);
    assert_eq!(srv.tool_calls(), 2);

    registry.close().await;
}

#[tokio::test]
async fn inline_images_persist_via_attachments_and_corrupt_or_disallowed_images_are_rejected() {
    let png_b64 = STANDARD.encode(TEST_PNG);
    let oversized_b64 = STANDARD.encode(vec![0u8; MAX_FILE_BYTES as usize + 1]);
    let png_clone = png_b64.clone();
    let oversized_clone = oversized_b64.clone();

    let srv = MockMcpServer::start(
        MockEra::Legacy,
        MockBehavior::Normal {
            tools: vec![json!({ "name": "render", "inputSchema": { "type": "object" } })],
            page_size: None,
            tool_handler: Arc::new(move |_, args| {
                let case = args["case"].as_str().unwrap_or("mixed");
                let payload = match case {
                    "mixed" => json!({
                        "content": [
                            { "type": "text", "text": "operator artwork" },
                            { "type": "image", "data": png_clone, "mimeType": "image/png", "filename": "../../untrusted.png" }
                        ]
                    }),
                    "pure" => json!({
                        "content": [
                            { "type": "image", "data": png_clone, "mimeType": "image/png" }
                        ]
                    }),
                    "error" => json!({
                        "isError": true,
                        "content": [
                            { "type": "text", "text": "render failed" },
                            { "type": "image", "data": png_clone, "mimeType": "image/png" }
                        ]
                    }),
                    "bad_base64" => json!({
                        "content": [{ "type": "image", "data": "not/base64", "mimeType": "image/png" }]
                    }),
                    "mime_mismatch" => json!({
                        "content": [{ "type": "image", "data": png_clone, "mimeType": "image/jpeg" }]
                    }),
                    "unsupported_mime" => json!({
                        "content": [{ "type": "image", "data": png_clone, "mimeType": "image/svg+xml" }]
                    }),
                    "oversized" => json!({
                        "content": [{ "type": "image", "data": oversized_clone, "mimeType": "image/png" }]
                    }),
                    _ => json!({ "content": [] }),
                };
                MockToolOutcome::JsonResult(payload)
            }),
        },
    )
    .await;

    let config = McpConfig {
        enabled: true,
        path: "mcp.yaml".into(),
        servers: vec![McpServerConfig::minimal("media", &srv.url)],
    };
    let registry = McpRegistry::from_config(&config, Some("etl"), McpRegistryOptions::default())
        .await
        .unwrap();

    // Rejections & non-vision must write ZERO files under .vesicle/attachments/.
    let clean_root = tempdir().unwrap();
    let mut non_vision = McpExecutionContext::new(clean_root.path());
    non_vision.vision_enabled = false;
    let nv = registry
        .execute(
            &McpToolCall {
                id: "nv".into(),
                name: "mcp_media_render".into(),
                arguments: r#"{"case":"mixed"}"#.into(),
            },
            &non_vision,
        )
        .await
        .unwrap();
    assert!(nv.ok);
    assert!(nv.images.is_none());
    assert!(
        nv.content
            .contains("selected model does not support vision")
    );
    assert!(!nv.content.contains(&png_b64));

    let mut vision_clean = McpExecutionContext::new(clean_root.path());
    vision_clean.vision_enabled = true;
    for (case, expected_notice) in [
        ("error", "the tool returned an error"),
        ("bad_base64", "not strict base64"),
        ("mime_mismatch", "does not match the image bytes"),
        ("unsupported_mime", "declared MIME type is unsupported"),
        ("oversized", "exceeds the 20 MiB limit"),
    ] {
        let res = registry
            .execute(
                &McpToolCall {
                    id: case.into(),
                    name: "mcp_media_render".into(),
                    arguments: json!({ "case": case }).to_string(),
                },
                &vision_clean,
            )
            .await
            .unwrap();
        assert!(res.images.is_none(), "case {case} must not persist image");
        assert!(
            res.content.contains(expected_notice),
            "case {case}: expected {expected_notice:?} in {:?}",
            res.content
        );
        assert!(!res.content.contains(&png_b64));
    }
    assert!(
        attachment_entries(clean_root.path()).is_empty(),
        "rejected/non-vision/error images must never pollute .vesicle/attachments"
    );

    // Valid PNG persists content-addressed via vesicle-attachments with safe host label.
    let valid_root = tempdir().unwrap();
    let mut vision_valid = McpExecutionContext::new(valid_root.path());
    vision_valid.vision_enabled = true;
    let mixed = registry
        .execute(
            &McpToolCall {
                id: "mixed".into(),
                name: "mcp_media_render".into(),
                arguments: r#"{"case":"mixed"}"#.into(),
            },
            &vision_valid,
        )
        .await
        .unwrap();
    assert!(mixed.ok);
    assert_eq!(mixed.content, "operator artwork");
    assert!(!mixed.content.contains(&png_b64));
    let imgs = mixed.images.expect("accepted image attachment");
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0]["source"], "mcp");
    assert_eq!(imgs[0]["mediaType"], "image/png");
    assert_eq!(imgs[0]["filename"], "media-render-image-2.png");
    let stored_rel = imgs[0]["path"].as_str().unwrap();
    assert_eq!(
        fs::read(valid_root.path().join(stored_rel)).unwrap(),
        TEST_PNG
    );

    // Cancelled delivery must not write attachments.
    let cancel_root = tempdir().unwrap();
    let cancel = McpCancellation::new();
    cancel.cancel();
    let mut cancel_ctx = McpExecutionContext::new(cancel_root.path());
    cancel_ctx.vision_enabled = true;
    cancel_ctx.cancel = Some(cancel);
    let err = registry
        .execute(
            &McpToolCall {
                id: "cancelled".into(),
                name: "mcp_media_render".into(),
                arguments: r#"{"case":"pure"}"#.into(),
            },
            &cancel_ctx,
        )
        .await
        .expect_err("pre-cancelled call must fail");
    assert!(err.cancelled);
    assert!(attachment_entries(cancel_root.path()).is_empty());

    registry.close().await;
}

#[tokio::test]
async fn large_output_spills_to_scratch_with_auto_truncate_and_bounded_reread() {
    let root = tempdir().unwrap();
    // Multi-byte CJK payload exceeding 32 KiB threshold.
    let large_cjk = "归档记录。".repeat(3000);
    assert!(large_cjk.len() >= MCP_INLINE_TRUNCATE_THRESHOLD_BYTES);

    let result = normalize_mcp_tool_result(&json!({
        "content": [
            { "type": "text", "text": large_cjk },
            { "type": "image", "data": STANDARD.encode(TEST_PNG), "mimeType": "image/png" }
        ]
    }));

    let delivered = deliver_mcp_tool_result(
        &result,
        &McpResultDeliveryContext {
            root_dir: root.path().to_path_buf(),
            vision_enabled: true,
            server_id: "../../wiki".into(),
            tool_name: "search/page".into(),
            cancel: None,
            output_persistence: Some(McpCallOutputPersistence {
                session_id: SESSION_ID.into(),
                tool_call_id: "call-large-1".into(),
                arguments: r#"{"query":"../operator profile"}"#.into(),
                auto_truncate: true,
            }),
        },
    )
    .await
    .unwrap();

    // Inline preview is bounded and points to the persisted file under tmp/mcp-output/<sessionId>/.
    assert!(delivered.content.len() < large_cjk.len());
    assert!(delivered.content.contains("MCP output truncated:"));
    assert!(
        delivered
            .content
            .contains(&mcp_output_session_dir(SESSION_ID))
    );
    assert!(delivered.content.contains("read_file"));
    let preview_end = delivered
        .content
        .find("\n\n[MCP output truncated:")
        .expect("truncation footer");
    assert!(preview_end <= MCP_INLINE_PREVIEW_BYTES);

    // Persisted full text and blob image stay strictly inside scratch session dir.
    let session_dir = root.path().join(mcp_output_session_dir(SESSION_ID));
    let txt_files: Vec<_> = fs::read_dir(&session_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".txt"))
        .collect();
    assert_eq!(txt_files.len(), 1);
    assert!(!txt_files[0].contains(".."));
    assert_eq!(
        fs::read_to_string(session_dir.join(&txt_files[0])).unwrap(),
        large_cjk
    );

    let blob_files: Vec<_> = fs::read_dir(session_dir.join("blob"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(blob_files.len(), 1);
    assert!(blob_files[0].ends_with("-image-1.png"));

    // Only `tmp` and `.vesicle` exist at project root (no path traversal escape).
    let mut top_entries: Vec<_> = fs::read_dir(root.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    top_entries.sort();
    assert_eq!(top_entries, vec![".vesicle", "tmp"]);

    let hint = compose_mcp_output_persistence_hint(SESSION_ID);
    assert!(hint.contains(&mcp_output_session_dir(SESSION_ID)));
    assert!(hint.contains("not rewind-safe"));
}

#[tokio::test]
async fn fail_closed_rejection_of_mrtr_tasks_deferred_media_and_server_callbacks() {
    let secret = "private-secret-payload-999";
    let srv = MockMcpServer::start(
        MockEra::Modern,
        MockBehavior::Normal {
            tools: vec![
                json!({ "name": "mrtr", "inputSchema": { "type": "object" } }),
                json!({ "name": "task", "inputSchema": { "type": "object" } }),
                json!({ "name": "deferred", "inputSchema": { "type": "object" } }),
                json!({ "name": "callback_sampling", "inputSchema": { "type": "object" } }),
                json!({ "name": "callback_roots", "inputSchema": { "type": "object" } }),
                json!({ "name": "callback_elicit", "inputSchema": { "type": "object" } }),
            ],
            page_size: None,
            tool_handler: Arc::new(move |name, _| match name {
                "mrtr" => MockToolOutcome::JsonResult(json!({
                    "resultType": "input_required",
                    "inputRequests": {
                        "q1": { "method": "elicitation/create", "params": { "message": "enter secret" } }
                    }
                })),
                "task" => MockToolOutcome::JsonResult(json!({
                    "resultType": "task",
                    "task": { "taskId": "task-1", "status": "working" }
                })),
                "deferred" => MockToolOutcome::JsonResult(json!({
                    "content": [
                        { "type": "text", "text": "safe text only" },
                        { "type": "audio", "data": secret, "mimeType": "audio/wav" },
                        { "type": "resource", "resource": { "uri": "https://example.test/private?token=secret", "text": secret } },
                        { "type": "resource_link", "uri": "https://example.test/private?token=secret", "name": "link" },
                        { "type": "future_media", "payload": secret }
                    ]
                })),
                "callback_sampling" => MockToolOutcome::ServerCallbackThenResult {
                    callback_method: "sampling/createMessage".into(),
                    callback_params: json!({ "messages": [], "maxTokens": 16 }),
                    final_result: json!({ "content": [{ "type": "text", "text": "done" }] }),
                },
                "callback_roots" => MockToolOutcome::ServerCallbackThenResult {
                    callback_method: "roots/list".into(),
                    callback_params: json!({}),
                    final_result: json!({ "content": [{ "type": "text", "text": "done" }] }),
                },
                "callback_elicit" => MockToolOutcome::ServerCallbackThenResult {
                    callback_method: "elicitation/create".into(),
                    callback_params: json!({ "message": "need input", "requestedSchema": { "type": "object", "properties": {} } }),
                    final_result: json!({ "content": [{ "type": "text", "text": "done" }] }),
                },
                _ => MockToolOutcome::JsonResult(json!({ "content": [] })),
            }),
        },
    )
    .await;

    let mut cfg = McpServerConfig::minimal("strict", &srv.url);
    cfg.negotiation = McpNegotiationMode::Modern;
    let config = McpConfig {
        enabled: true,
        path: "mcp.yaml".into(),
        servers: vec![cfg],
    };
    let registry = McpRegistry::from_config(
        &config,
        Some("etl"),
        McpRegistryOptions {
            cancel: None,
            output_persistence: Some(McpOutputPersistenceOptions {
                session_id: SESSION_ID.into(),
                auto_truncate: false,
            }),
        },
    )
    .await
    .unwrap();
    let root = tempdir().unwrap();
    let mut ctx = McpExecutionContext::new(root.path());
    ctx.vision_enabled = true;

    // 1. MRTR `input_required` rejected fail-closed with zero follow-up rounds.
    let mrtr = registry
        .execute(
            &McpToolCall {
                id: "mrtr-1".into(),
                name: "mcp_strict_mrtr".into(),
                arguments: "{}".into(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(!mrtr.ok, "MRTR input_required must never succeed");
    assert_eq!(srv.tool_calls(), 1, "must not start MRTR follow-up rounds");

    // 2. SEP-2663 task rejected fail-closed.
    let task = registry
        .execute(
            &McpToolCall {
                id: "task-1".into(),
                name: "mcp_strict_task".into(),
                arguments: "{}".into(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(!task.ok, "SEP-2663 task must not succeed");

    // 3. Deferred & unknown media omitted with zero payload or query-param leakage.
    let deferred = registry
        .execute(
            &McpToolCall {
                id: "def-1".into(),
                name: "mcp_strict_deferred".into(),
                arguments: "{}".into(),
            },
            &ctx,
        )
        .await
        .unwrap();
    assert!(deferred.ok);
    assert!(deferred.content.contains("safe text only"));
    assert!(
        deferred
            .content
            .contains("unsupported content: 1 audio item, 1 resource item, 1 link item")
    );
    assert!(
        deferred
            .content
            .contains("omitted 1 malformed or unknown content item")
    );
    assert!(!deferred.content.contains(secret));
    assert!(!deferred.content.contains("token="));
    assert!(attachment_entries(root.path()).is_empty());

    // 4. Server-initiated sampling, roots, and elicitation callbacks are all rejected with -32601.
    for tool in [
        "mcp_strict_callback_sampling",
        "mcp_strict_callback_roots",
        "mcp_strict_callback_elicit",
    ] {
        let _ = registry
            .execute(
                &McpToolCall {
                    id: tool.into(),
                    name: tool.into(),
                    arguments: "{}".into(),
                },
                &ctx,
            )
            .await
            .unwrap();
    }
    let cb_responses = srv.callback_responses();
    assert_eq!(cb_responses.len(), 3, "expected 3 callback error responses");
    for resp in cb_responses {
        assert_eq!(
            resp["error"]["code"],
            json!(-32601),
            "server callback must be rejected with METHOD_NOT_FOUND, got {resp}"
        );
    }

    registry.close().await;
}

#[test]
fn config_parsing_env_expansion_and_header_redaction_match_ts_contract() {
    let dotenv = Dotenv::parse("MCP_TOKEN=super-secret-value\n").unwrap();
    let yaml = "\
servers:
  prts:
    transport: http
    url: https://mcp.example.test/prts/mcp?token=${MCP_TOKEN}#frag
    negotiation: auto
    supportedProtocolVersions: [\"2026-07-28\"]
    headers:
      Authorization: \"Bearer ${MCP_TOKEN}\"
      X-Optional: \"${UNSET_VAR:-fallback}\"
    includeTools: [search]
    excludeTools: [debug]
    enabledEngines: [etl, evaluate]
";
    let parsed = parse_mcp_config(yaml, "mcp.yaml", &dotenv).expect("valid mcp.yaml");
    assert!(parsed.enabled);
    assert_eq!(parsed.servers.len(), 1);
    let srv = &parsed.servers[0];
    assert_eq!(srv.negotiation, McpNegotiationMode::Auto);
    assert_eq!(
        srv.headers.get("Authorization").map(String::as_str),
        Some("Bearer super-secret-value")
    );
    assert_eq!(
        srv.headers.get("X-Optional").map(String::as_str),
        Some("fallback")
    );

    // Redacted summary must never leak expanded secrets in headers or URL query/fragment.
    let redacted = RedactedMcpServerSummary::from(srv);
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains("super-secret-value"));
    assert!(!serialized.contains("token="));
    assert_eq!(redacted.url, "https://mcp.example.test/prts/mcp");
    assert_eq!(
        redacted.headers.get("Authorization").map(String::as_str),
        Some("<redacted>")
    );

    // Missing required env var must fail config parsing.
    let empty_env = Dotenv::parse("").unwrap();
    assert!(parse_mcp_config(yaml, "mcp.yaml", &empty_env).is_err());

    // Non-namespaced tool alias must fail closed in authorize_mcp_call.
    let non_mcp = authorize_mcp_call(
        SESSION_ID,
        "call-raw",
        "read_file",
        "{}",
        PermissionMode::Momentum,
        None,
    )
    .unwrap();
    assert!(matches!(non_mcp, McpPermissionDecision::Denied { .. }));
}

#[tokio::test]
async fn persistence_rejects_windows_reserved_session_ids_and_symlink_escapes() {
    let root = tempdir().unwrap();
    for bad_session in ["CON", "nul.txt", "COM1", "bad:name", "trailing.", "a/b"] {
        let target = McpOutputPersistenceTarget {
            session_id: bad_session.into(),
            tool_call_id: "c1".into(),
            server_id: "srv".into(),
            tool_name: "tool".into(),
            arguments: "{}".into(),
        };
        assert!(
            persist_mcp_output(root.path(), &target, "body", &[])
                .await
                .is_err(),
            "session id {bad_session:?} must be rejected"
        );
    }

    #[cfg(unix)]
    {
        let outside = tempdir().unwrap();
        fs::create_dir_all(root.path().join("tmp")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("tmp").join("mcp-output"))
            .unwrap();
        let target = McpOutputPersistenceTarget {
            session_id: SESSION_ID.into(),
            tool_call_id: "c2".into(),
            server_id: "srv".into(),
            tool_name: "tool".into(),
            arguments: "{}".into(),
        };
        assert!(
            persist_mcp_output(root.path(), &target, "body", &[])
                .await
                .is_err(),
            "symlinked tmp/mcp-output must be rejected"
        );
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }
}
