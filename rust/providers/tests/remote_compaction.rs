//! Offline integration tests for OpenAI Responses remote compaction
//! (`standalone -> 404 -> inline v2`), owner-qualified variant caching,
//! `ResponsesNativeCompactionHook` integration with `vesicle_compact`,
//! `commit_compact` WebSocket invalidation, and portable durability on cancel/failure.

mod common;

use std::{
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::{MockResponse, MockServer};
use serde_json::{Value, json};
use tempfile::TempDir;
use vesicle_compact::{
    Cancellation, CompactPhase, CompactReason, CompactSession, CompactTrigger, CompactionBackend,
    CompactionSummarizer, MessageRole, ModelRef, PortableCompactionOptions,
    PortableCompactionOutcome, SummaryError, VesicleMessage, VesicleRequest, compact_conversation,
    run_portable_compaction,
};
use vesicle_providers::{
    OpenAiResponsesAdapter, PROVIDER_NATIVE_CHECKPOINT_KIND, ProviderAdapterConfig,
    ProviderCompactRequest, ProviderErrorKind, ProviderProtocol, ProviderRequest,
    ResponsesCompactVariant, ResponsesNativeCompactionHook, ResponsesProfile, RetryPolicy,
    cached_responses_compact_variant, close_provider_session,
    openai_responses::websocket::{
        DEFAULT_WS_ROTATE_AFTER, SessionSocketOptions, responses_websocket_session,
    },
    reset_responses_compact_variant_cache,
};

struct StaticSummarizer(String);

impl CompactionSummarizer for StaticSummarizer {
    fn summarize(
        &mut self,
        _: &VesicleRequest<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<String, SummaryError> {
        cancellation.check()?;
        Ok(self.0.clone())
    }
}

fn seed_multi_turn_session(root: &Path, session_id: &str) -> std::path::PathBuf {
    let sessions_dir = root.join(".vesicle").join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let path = sessions_dir.join(format!("{session_id}.jsonl"));
    // Two complete turns so select_replacement evicts turn 1 and retains turn 2.
    let records = [
        json!({
            "sessionId": session_id,
            "uuid": "sys-1",
            "parentUuid": null,
            "role": "system",
            "content": "System prompt.",
            "ts": "2026-08-20T00:00:00.000Z"
        }),
        json!({
            "sessionId": session_id,
            "uuid": "u-1",
            "parentUuid": "sys-1",
            "role": "user",
            "content": "Remember codeword ALPHA-42 and draft chapter one.",
            "logicalTurnId": "turn-1",
            "ts": "2026-08-20T00:00:01.000Z"
        }),
        json!({
            "sessionId": session_id,
            "uuid": "a-1",
            "parentUuid": "u-1",
            "role": "assistant",
            "content": "Noted ALPHA-42 and drafted chapter one.",
            "logicalTurnId": "turn-1",
            "providerRoundId": "round-1",
            "ts": "2026-08-20T00:00:02.000Z"
        }),
        json!({
            "sessionId": session_id,
            "uuid": "u-2",
            "parentUuid": "a-1",
            "role": "user",
            "content": "Now revise the opening scene.",
            "logicalTurnId": "turn-2",
            "ts": "2026-08-20T00:00:03.000Z"
        }),
        json!({
            "sessionId": session_id,
            "uuid": "a-2",
            "parentUuid": "u-2",
            "role": "assistant",
            "content": "Revised the opening scene with sharper pacing.",
            "logicalTurnId": "turn-2",
            "providerRoundId": "round-2",
            "ts": "2026-08-20T00:00:04.000Z"
        }),
    ];
    let mut text = String::new();
    for rec in &records {
        text.push_str(&rec.to_string());
        text.push('\n');
    }
    fs::write(&path, text).unwrap();
    path
}

fn responses_config(
    base_url: &str,
    model: &str,
    profile: ResponsesProfile,
    session_id: Option<&str>,
) -> ProviderAdapterConfig {
    let mut cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        format!("{base_url}/v1"),
        "sk-compact-secret",
        model,
    );
    cfg.responses_profile = Some(profile);
    cfg.remote_compact_capable = true;
    cfg.session_id = session_id.map(str::to_owned);
    cfg.retry_policy = RetryPolicy {
        max_retries: 0,
        base_delay_ms: 5,
        max_delay_ms: 5,
    };
    cfg
}

fn standalone_compact_ok(token: &str) -> MockResponse {
    MockResponse::json(
        200,
        json!({
            "id": "cmp_1",
            "object": "response.compaction",
            "output": [
                { "type": "compaction", "encrypted_content": token },
                { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "retained tail" }] }
            ],
            "usage": { "input_tokens": 50, "output_tokens": 12, "total_tokens": 62 }
        }),
    )
}

fn inline_v2_compact_ok(token: &str) -> MockResponse {
    MockResponse::json(
        200,
        json!({
            "id": "resp_cmp_v2",
            "object": "response",
            "status": "completed",
            "output": [
                { "type": "compaction", "encrypted_content": token }
            ],
            "usage": { "input_tokens": 40, "output_tokens": 10, "total_tokens": 50 }
        }),
    )
}

#[tokio::test]
async fn standalone_200_caches_variant_installs_checkpoint_and_invalidates_ws_continuation() {
    reset_responses_compact_variant_cache();
    let server = MockServer::start(vec![
        standalone_compact_ok("enc_standalone_1"),
        standalone_compact_ok("enc_standalone_2"),
        MockResponse::json(
            200,
            json!({
                "id": "resp_after_compact",
                "object": "response",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "ALPHA-42" }]
                }],
                "usage": { "input_tokens": 20, "output_tokens": 3, "total_tokens": 23 }
            }),
        ),
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let session_id = "compact-standalone-session";
    let jsonl_path = seed_multi_turn_session(tmp.path(), session_id);

    // Register a WebSocket session with an existing continuation to verify commit_compact clears it.
    close_provider_session(session_id);
    let ws_session = responses_websocket_session(SessionSocketOptions {
        session_id: session_id.into(),
        owner: "o".into(),
        base_url: format!("{}/v1", server.base_url),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: None,
        proxy_fingerprint: None,
        tls_ca_pems: Vec::new(),
    });
    assert!(ws_session.needs_prewarm());

    let cfg = responses_config(
        &server.base_url,
        "gpt-5.6-standalone",
        ResponsesProfile::OpenAiPublic,
        Some(session_id),
    );
    let adapter = OpenAiResponsesAdapter::new(cfg).unwrap();
    let owner = adapter.owner_key("gpt-5.6-standalone").unwrap();
    let mut hook = ResponsesNativeCompactionHook::new(adapter.clone());

    let root = tmp.path().to_path_buf();
    let compacted = tokio::task::spawn_blocking(move || {
        let model = ModelRef {
            provider: "openai".into(),
            model: "gpt-5.6-standalone".into(),
        };
        let system = vec!["System prompt.".to_owned()];
        let session = CompactSession {
            root: &root,
            session_id,
            engine: "etl",
            model: &model,
            system: &system,
            generation: None,
            instructions: None,
            context_window: Some(128_000.0),
            cancellation: Cancellation::None,
        };
        let mut summarizer = StaticSummarizer("<summary>Turn 1 kept ALPHA-42.</summary>".into());
        let mut backend = CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: Some(&mut hook),
        };
        let result = compact_conversation(&session, &mut backend).unwrap();
        (result, hook)
    })
    .await
    .unwrap();

    let (result, hook) = compacted;
    assert_eq!(
        hook.last_variant(),
        Some(ResponsesCompactVariant::Standalone)
    );
    assert!(hook.commit_called());
    assert_eq!(
        cached_responses_compact_variant(&owner),
        Some(ResponsesCompactVariant::Standalone)
    );
    assert!(ws_session.last_response_id().is_none());

    // Subsequent remote compact hits /responses/compact directly.
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6-standalone".into(),
    };
    let msgs: Vec<VesicleMessage> =
        serde_json::from_value(result.snapshot["messages"].clone()).unwrap();
    let native_ckpt = msgs
        .iter()
        .find(|m| m.kind.as_deref() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND))
        .expect("compacted snapshot exposes provider-native-checkpoint marker");
    assert!(native_ckpt.provider_state.is_some());

    let second = adapter
        .compact_remote(&ProviderCompactRequest {
            id: "compact-2",
            model: &model,
            messages: &msgs,
            project_root: None,
            cancel: None,
            on_retry: None,
        })
        .await
        .unwrap();
    assert_eq!(second.variant, ResponsesCompactVariant::Standalone);

    // Next normal request replays the encrypted compaction window from the installed checkpoint.
    let replay_msgs = vec![
        native_ckpt.clone(),
        VesicleMessage {
            role: MessageRole::User,
            content: "What is the codeword?".into(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: None,
        },
    ];
    let reply = adapter
        .complete_async(&ProviderRequest {
            id: "replay-1",
            model: &model,
            system: &[],
            messages: &replay_msgs,
            tools: &[],
            generation: None,
            reasoning_tier: None,
            web_search: false,
            project_root: None,
            cancel: None,
            on_retry: None,
        })
        .await
        .unwrap();
    assert_eq!(reply.content, "ALPHA-42");

    let captured = server.captured();
    assert_eq!(captured.len(), 3);
    assert_eq!(captured[0].path, "/v1/responses/compact");
    assert_eq!(captured[1].path, "/v1/responses/compact");
    assert_eq!(captured[2].path, "/v1/responses");
    assert_eq!(
        captured[2].json_body()["input"][0]["encrypted_content"],
        "enc_standalone_1"
    );

    let raw_jsonl = fs::read_to_string(&jsonl_path).unwrap();
    assert!(!raw_jsonl.contains("compaction_trigger"));
    close_provider_session(session_id);
}

#[tokio::test]
async fn standalone_404_negotiates_inline_v2_caches_per_owner_and_never_persists_sentinel() {
    reset_responses_compact_variant_cache();
    let server = MockServer::start(vec![
        // Owner A attempt 1: standalone 404 -> inline v2 200.
        MockResponse::json(404, json!({ "error": { "message": "not found" } })),
        inline_v2_compact_ok("enc_v2_owner_a_1"),
        // Owner A attempt 2: cached InlineV2 skips /responses/compact completely!
        inline_v2_compact_ok("enc_v2_owner_a_2"),
        // Owner B (different model on same endpoint): probes /responses/compact first!
        standalone_compact_ok("enc_v1_owner_b"),
    ])
    .await;

    let tmp = TempDir::new().unwrap();
    let session_id = "compact-inline-v2-session";
    let jsonl_path = seed_multi_turn_session(tmp.path(), session_id);

    let cfg_a = responses_config(
        &server.base_url,
        "gpt-5.6-relay-a",
        ResponsesProfile::OpenAiPublic,
        Some(session_id),
    );
    let adapter_a = OpenAiResponsesAdapter::new(cfg_a).unwrap();
    let owner_a = adapter_a.owner_key("gpt-5.6-relay-a").unwrap();
    let mut hook_a = ResponsesNativeCompactionHook::new(adapter_a.clone());

    let root = tmp.path().to_path_buf();
    let (res_a, hook_a) = tokio::task::spawn_blocking(move || {
        let model = ModelRef {
            provider: "openai".into(),
            model: "gpt-5.6-relay-a".into(),
        };
        let system = vec!["System prompt.".to_owned()];
        let session = CompactSession {
            root: &root,
            session_id,
            engine: "etl",
            model: &model,
            system: &system,
            generation: None,
            instructions: None,
            context_window: None,
            cancellation: Cancellation::None,
        };
        let mut summarizer = StaticSummarizer("<summary>Relay v2 summary.</summary>".into());
        let mut backend = CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: Some(&mut hook_a),
        };
        let out = compact_conversation(&session, &mut backend).unwrap();
        (out, hook_a)
    })
    .await
    .unwrap();

    assert_eq!(
        hook_a.last_variant(),
        Some(ResponsesCompactVariant::InlineV2)
    );
    assert!(hook_a.commit_called());
    assert_eq!(
        cached_responses_compact_variant(&owner_a),
        Some(ResponsesCompactVariant::InlineV2)
    );

    // Sentinel MUST NEVER appear in session JSONL or projected messages!
    let raw_jsonl = fs::read_to_string(&jsonl_path).unwrap();
    assert!(!raw_jsonl.contains("compaction_trigger"));
    assert!(!res_a.snapshot.to_string().contains("compaction_trigger"));

    // Second compaction for Owner A goes straight to POST /v1/responses (no 404 probe).
    let model_a = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6-relay-a".into(),
    };
    let simple_msgs = vec![VesicleMessage {
        role: MessageRole::User,
        content: "hello".into(),
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: None,
    }];
    let second_a = adapter_a
        .compact_remote(&ProviderCompactRequest {
            id: "compact-a-2",
            model: &model_a,
            messages: &simple_msgs,
            project_root: None,
            cancel: None,
            on_retry: None,
        })
        .await
        .unwrap();
    assert_eq!(second_a.variant, ResponsesCompactVariant::InlineV2);

    // Different model (Owner B) must still probe standalone /responses/compact first.
    let cfg_b = responses_config(
        &server.base_url,
        "gpt-5.6-relay-b",
        ResponsesProfile::OpenAiPublic,
        Some(session_id),
    );
    let adapter_b = OpenAiResponsesAdapter::new(cfg_b).unwrap();
    let model_b = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6-relay-b".into(),
    };
    let first_b = adapter_b
        .compact_remote(&ProviderCompactRequest {
            id: "compact-b-1",
            model: &model_b,
            messages: &simple_msgs,
            project_root: None,
            cancel: None,
            on_retry: None,
        })
        .await
        .unwrap();
    assert_eq!(first_b.variant, ResponsesCompactVariant::Standalone);

    let captured = server.captured();
    assert_eq!(captured.len(), 4);
    assert_eq!(captured[0].path, "/v1/responses/compact");
    assert_eq!(captured[1].path, "/v1/responses");
    let v2_body = captured[1].json_body();
    assert_eq!(v2_body["store"], false);
    assert_eq!(v2_body["stream"], false);
    assert_eq!(v2_body["include"], json!(["reasoning.encrypted_content"]));
    let input = v2_body["input"].as_array().unwrap();
    assert_eq!(
        input.last().unwrap(),
        &json!({ "type": "compaction_trigger" })
    );
    // Owner A second call skipped /responses/compact!
    assert_eq!(captured[2].path, "/v1/responses");
    // Owner B probed /responses/compact!
    assert_eq!(captured[3].path, "/v1/responses/compact");
}

#[tokio::test]
async fn non_404_standalone_failure_stays_terminal_and_double_failure_reports_both() {
    reset_responses_compact_variant_cache();
    let server = MockServer::start(vec![
        // Case 1: standalone 500 -> stays terminal (NO inline v2 fallback!).
        MockResponse::json(500, json!({ "error": { "message": "upstream boom" } })),
        // Case 2: standalone 404 + inline v2 500 -> reports BOTH attempts.
        MockResponse::json(404, json!({ "error": { "message": "route missing" } })),
        MockResponse::json(
            500,
            json!({ "error": { "message": "inline backend crash" } }),
        ),
    ])
    .await;

    let cfg = responses_config(
        &server.base_url,
        "gpt-5.6-err",
        ResponsesProfile::OpenAiPublic,
        None,
    );
    let adapter = OpenAiResponsesAdapter::new(cfg).unwrap();
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6-err".into(),
    };
    let msgs = vec![VesicleMessage {
        role: MessageRole::User,
        content: "hello".into(),
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: None,
    }];
    let req = ProviderCompactRequest {
        id: "cmp-err",
        model: &model,
        messages: &msgs,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    let err_500 = adapter.compact_remote(&req).await.unwrap_err();
    assert_eq!(err_500.kind, ProviderErrorKind::HttpError);
    assert_eq!(err_500.status, Some(500));
    assert!(err_500.message.contains("upstream boom"));
    assert_eq!(server.captured().len(), 1);
    assert_eq!(server.captured()[0].path, "/v1/responses/compact");

    let err_both = adapter.compact_remote(&req).await.unwrap_err();
    assert_eq!(err_both.status, Some(500));
    assert!(
        err_both.message.contains("/responses/compact") && err_both.message.contains("404"),
        "expected standalone 404 note in error: {}",
        err_both.message
    );
    assert!(err_both.message.contains("inline backend crash"));
    assert_eq!(server.captured().len(), 3);
    assert_eq!(server.captured()[1].path, "/v1/responses/compact");
    assert_eq!(server.captured()[2].path, "/v1/responses");
}

#[tokio::test]
async fn mid_flight_cancel_leaves_zero_checkpoint_and_remote_failure_preserves_portable_recovery() {
    reset_responses_compact_variant_cache();

    // 1. Mid-flight cancellation during remote compaction leaves session JSONL untouched.
    let hang_server = MockServer::start(vec![MockResponse::Hang {
        delay: Duration::from_secs(5),
    }])
    .await;
    let tmp_cancel = TempDir::new().unwrap();
    let sid_cancel = "compact-cancel-durability";
    let jsonl_cancel = seed_multi_turn_session(tmp_cancel.path(), sid_cancel);
    let before_bytes = fs::read(&jsonl_cancel).unwrap();

    let cfg_cancel = responses_config(
        &hang_server.base_url,
        "gpt-5.6-cancel",
        ResponsesProfile::OpenAiPublic,
        Some(sid_cancel),
    );
    let adapter_cancel = OpenAiResponsesAdapter::new(cfg_cancel).unwrap();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let flag_trigger = cancel_flag.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        flag_trigger.store(true, Ordering::Release);
    });

    let root_cancel = tmp_cancel.path().to_path_buf();
    let (cancel_outcome, cancel_hook) = tokio::task::spawn_blocking(move || {
        let model = ModelRef {
            provider: "openai".into(),
            model: "gpt-5.6-cancel".into(),
        };
        let system = vec!["System prompt.".to_owned()];
        let session = CompactSession {
            root: &root_cancel,
            session_id: sid_cancel,
            engine: "etl",
            model: &model,
            system: &system,
            generation: None,
            instructions: None,
            context_window: None,
            cancellation: Cancellation::Flag(&cancel_flag),
        };
        let mut summarizer = StaticSummarizer("<summary>Should not install.</summary>".into());
        let mut hook = ResponsesNativeCompactionHook::new(adapter_cancel);
        let mut backend = CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: Some(&mut hook),
        };
        let outcome = run_portable_compaction(
            &session,
            PortableCompactionOptions {
                expected_head: None,
                trigger: CompactTrigger::Manual,
                phase: CompactPhase::Manual,
                reason: CompactReason::Requested,
                reattach: &[],
                lost_skills: &[],
                automatic_budget: None,
            },
            &mut backend,
        )
        .unwrap();
        (outcome, hook)
    })
    .await
    .unwrap();

    assert!(matches!(
        cancel_outcome,
        PortableCompactionOutcome::Cancelled { .. }
    ));
    assert!(!cancel_hook.commit_called());
    // Byte-for-byte identical JSONL: zero half-checkpoint installed!
    assert_eq!(fs::read(&jsonl_cancel).unwrap(), before_bytes);

    // 2. Remote compaction failure (500) still installs valid portable checkpoint without native state.
    let fail_server = MockServer::start(vec![MockResponse::json(
        500,
        json!({ "error": { "message": "remote compact unavailable" } }),
    )])
    .await;
    let tmp_fail = TempDir::new().unwrap();
    let sid_fail = "compact-portable-fallback";
    seed_multi_turn_session(tmp_fail.path(), sid_fail);

    let cfg_fail = responses_config(
        &fail_server.base_url,
        "gpt-5.6-fallback",
        ResponsesProfile::OpenAiPublic,
        Some(sid_fail),
    );
    let adapter_fail = OpenAiResponsesAdapter::new(cfg_fail).unwrap();
    let root_fail = tmp_fail.path().to_path_buf();
    let (fail_outcome, fail_hook) = tokio::task::spawn_blocking(move || {
        let model = ModelRef {
            provider: "openai".into(),
            model: "gpt-5.6-fallback".into(),
        };
        let system = vec!["System prompt.".to_owned()];
        let session = CompactSession {
            root: &root_fail,
            session_id: sid_fail,
            engine: "etl",
            model: &model,
            system: &system,
            generation: None,
            instructions: None,
            context_window: None,
            cancellation: Cancellation::None,
        };
        let mut summarizer =
            StaticSummarizer("<summary>Portable summary remains authoritative.</summary>".into());
        let mut hook = ResponsesNativeCompactionHook::new(adapter_fail);
        let mut backend = CompactionBackend {
            summarizer: &mut summarizer,
            native_hook: Some(&mut hook),
        };
        let outcome = run_portable_compaction(
            &session,
            PortableCompactionOptions {
                expected_head: None,
                trigger: CompactTrigger::Manual,
                phase: CompactPhase::Manual,
                reason: CompactReason::Requested,
                reattach: &[],
                lost_skills: &[],
                automatic_budget: None,
            },
            &mut backend,
        )
        .unwrap();
        (outcome, hook)
    })
    .await
    .unwrap();

    match fail_outcome {
        PortableCompactionOutcome::Completed(done) => {
            assert!(!done.native_projection_installed);
            assert!(
                done.summary
                    .contains("Portable summary remains authoritative.")
            );
            assert!(!fail_hook.commit_called());
            assert!(fail_hook.last_error().is_some());
            // Portable history is valid and contains the retained turn + summary.
            let messages = done.snapshot["messages"].as_array().unwrap();
            assert!(messages.iter().any(|m: &Value| {
                m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("Portable summary remains authoritative."))
            }));
            assert!(
                !messages
                    .iter()
                    .any(|m| m["kind"].as_str() == Some(PROVIDER_NATIVE_CHECKPOINT_KIND))
            );
        }
        other => panic!("expected portable completion despite remote failure, got {other:?}"),
    }
}
