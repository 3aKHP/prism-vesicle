//! Real loopback `tokio-tungstenite` WebSocket + HTTP fallback integration tests
//! for `openai-public` and `codex-beta-2026-02-06`.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request as WsRequest, Response as WsResponse},
    },
};
use vesicle_agent_loop::provider::{
    MessageRole, ModelRef, ProviderAdapter, ProviderStreamEvent, VesicleMessage, VesicleRequest,
};
use vesicle_providers::{
    CancelToken, ProviderAdapterConfig, ProviderErrorKind, ProviderProtocol, ProviderRequest,
    ResponsesProfile, ResponsesTransport, close_provider_session, create_core_provider_adapter,
    openai_responses::{
        OpenAiResponsesAdapter,
        websocket::{DEFAULT_WS_ROTATE_AFTER, SessionSocketOptions, responses_websocket_session},
    },
};

type WsAction = Arc<dyn Fn(usize, Value) -> WsReply + Send + Sync>;

enum WsReply {
    Frames(Vec<Value>),
    FramesThenClose(Vec<Value>),
    Hang(Duration),
}

struct DualServer {
    base_url: String,
    ws_connections: Arc<AtomicUsize>,
    ws_headers: Arc<Mutex<Vec<HashMap<String, String>>>>,
    ws_requests: Arc<Mutex<Vec<Value>>>,
    http_requests: Arc<Mutex<Vec<Value>>>,
    handle: JoinHandle<()>,
}

impl DualServer {
    async fn start(ws_handler: WsAction, http_sse_reply: Option<Vec<Value>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let ws_connections = Arc::new(AtomicUsize::new(0));
        let ws_headers = Arc::new(Mutex::new(Vec::new()));
        let ws_requests = Arc::new(Mutex::new(Vec::new()));
        let http_requests = Arc::new(Mutex::new(Vec::new()));

        let ws_conns_c = ws_connections.clone();
        let ws_headers_c = ws_headers.clone();
        let ws_reqs_c = ws_requests.clone();
        let http_reqs_c = http_requests.clone();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let ws_handler = ws_handler.clone();
                let http_sse_reply = http_sse_reply.clone();
                let ws_conns_c = ws_conns_c.clone();
                let ws_headers_c = ws_headers_c.clone();
                let ws_reqs_c = ws_reqs_c.clone();
                let http_reqs_c = http_reqs_c.clone();

                tokio::spawn(async move {
                    let mut peek_buf = [0u8; 2048];
                    let Ok(n) = stream.peek(&mut peek_buf).await else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&peek_buf[..n]).to_ascii_lowercase();
                    if head.contains("upgrade: websocket") {
                        let conn_id = ws_conns_c.fetch_add(1, Ordering::SeqCst) + 1;
                        let captured_headers = Arc::new(Mutex::new(HashMap::new()));
                        let captured_c = captured_headers.clone();
                        #[allow(clippy::result_large_err)]
                        let accept_cb = move |req: &WsRequest, resp: WsResponse| {
                            let mut map = captured_c.lock().unwrap();
                            for (k, v) in req.headers() {
                                if let Ok(val) = v.to_str() {
                                    map.insert(k.as_str().to_ascii_lowercase(), val.to_owned());
                                }
                            }
                            Ok(resp)
                        };
                        let Ok(mut ws) = accept_hdr_async(stream, accept_cb).await else {
                            return;
                        };
                        ws_headers_c
                            .lock()
                            .unwrap()
                            .push(captured_headers.lock().unwrap().clone());

                        while let Some(Ok(frame)) = ws.next().await {
                            let Message::Text(text) = frame else {
                                if matches!(frame, Message::Close(_)) {
                                    break;
                                }
                                continue;
                            };
                            let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                                break;
                            };
                            ws_reqs_c.lock().unwrap().push(payload.clone());
                            match ws_handler(conn_id, payload) {
                                WsReply::Frames(frames) => {
                                    for f in frames {
                                        if ws
                                            .send(Message::Text(f.to_string().into()))
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                                WsReply::FramesThenClose(frames) => {
                                    for f in frames {
                                        let _ = ws.send(Message::Text(f.to_string().into())).await;
                                    }
                                    let _ = ws.close(None).await;
                                    return;
                                }
                                WsReply::Hang(delay) => {
                                    tokio::time::sleep(delay).await;
                                    let _ = ws.close(None).await;
                                    return;
                                }
                            }
                        }
                    } else {
                        handle_http_fallback(stream, http_reqs_c, http_sse_reply).await;
                    }
                });
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}/v1"),
            ws_connections,
            ws_headers,
            ws_requests,
            http_requests,
            handle,
        }
    }
}

impl Drop for DualServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn handle_http_fallback(
    mut stream: TcpStream,
    http_reqs: Arc<Mutex<Vec<Value>>>,
    sse_events: Option<Vec<Value>>,
) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let Ok(n) = stream.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut content_length = 0usize;
    for line in head.split("\r\n") {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let Ok(n) = stream.read(&mut tmp).await else {
            break;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    if let Ok(parsed) = serde_json::from_slice::<Value>(
        &buf[body_start..buf.len().min(body_start + content_length)],
    ) {
        http_reqs.lock().unwrap().push(parsed);
    }

    let mut body = String::new();
    for ev in sse_events.unwrap_or_default() {
        body.push_str(&format!("event: message\ndata: {ev}\n\n"));
    }
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn completed_event(id: &str, text: &str, input_tokens: u64, output_tokens: u64) -> Value {
    let output = if text.is_empty() {
        json!([])
    } else {
        json!([{
            "id": format!("msg_{id}"),
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }]
        }])
    };
    json!({
        "type": "response.completed",
        "response": {
            "id": id,
            "status": "completed",
            "output": output,
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens
            }
        }
    })
}

fn user_msg(content: &str) -> VesicleMessage {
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

fn ws_adapter(
    base_url: &str,
    api_key: &str,
    profile: ResponsesProfile,
    session_id: &str,
) -> OpenAiResponsesAdapter {
    let mut cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        base_url,
        api_key,
        "gpt-5.6",
    );
    cfg.responses_profile = Some(profile);
    cfg.responses_transport = Some(ResponsesTransport::WebSocket);
    cfg.session_id = Some(session_id.to_owned());
    OpenAiResponsesAdapter::new(cfg)
        .unwrap()
        .with_stream_retry_backoff(1, 5)
}

#[tokio::test]
async fn openai_public_ws_prewarm_sticky_continuation_billing_and_previous_response_not_found() {
    let session_id = "ws-public-sticky-test";
    let fail_once = Arc::new(AtomicUsize::new(0));
    let fail_once_c = fail_once.clone();
    let seq = Arc::new(AtomicUsize::new(0));
    let seq_c = seq.clone();

    let server = DualServer::start(
        Arc::new(move |conn_id, payload| {
            let n = seq_c.fetch_add(1, Ordering::SeqCst) + 1;
            if payload.get("generate").and_then(Value::as_bool) == Some(false) {
                return WsReply::Frames(vec![completed_event(
                    &format!("warm_{conn_id}_{n}"),
                    "",
                    10,
                    0,
                )]);
            }
            if payload.get("previous_response_id").and_then(Value::as_str) == Some("resp_turn2")
                && fail_once_c.fetch_add(1, Ordering::SeqCst) == 0
            {
                return WsReply::Frames(vec![json!({
                    "type": "error",
                    "error": {
                        "code": "previous_response_not_found",
                        "message": "Previous response not found."
                    }
                })]);
            }
            let id = match n {
                2 => "resp_turn1",
                3 => "resp_turn2",
                _ => "resp_recovered",
            };
            WsReply::Frames(vec![
                json!({ "type": "response.output_text.delta", "delta": format!("answer {id}") }),
                completed_event(id, &format!("answer {id}"), 2, 3),
            ])
        }),
        None,
    )
    .await;

    let adapter = ws_adapter(
        &server.base_url,
        "sk-ws-public",
        ResponsesProfile::OpenAiPublic,
        session_id,
    );
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };

    // Turn 1: prewarms once, merges prewarm usage (10+2=12 input, context=2).
    let turn1_msgs = vec![user_msg("first")];
    let req1 = ProviderRequest {
        id: "req_1",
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
    let r1 = adapter.stream_async(&req1, |_| {}).await.unwrap();
    assert_eq!(r1.content, "answer resp_turn1");
    let u1 = r1.usage.as_ref().unwrap();
    assert_eq!(u1.context_input_tokens, Some(2.0));
    assert_eq!(u1.input_tokens, Some(12.0));
    assert_eq!(u1.output_tokens, Some(3.0));
    assert_eq!(u1.total_tokens, Some(15.0));

    // Turn 2: reuses the exact same WebSocket connection and sends only incremental input.
    let mut asst1 = user_msg(&r1.content);
    asst1.role = MessageRole::Assistant;
    asst1.provider_state = r1.provider_state.clone();
    let turn2_msgs = vec![user_msg("first"), asst1.clone(), user_msg("second")];
    let req2 = ProviderRequest {
        id: "req_2",
        messages: &turn2_msgs,
        ..req1
    };
    let r2 = adapter.stream_async(&req2, |_| {}).await.unwrap();
    assert_eq!(r2.content, "answer resp_turn2");
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 1);

    // Turn 3: hits previous_response_not_found -> opens new socket, prewarms full context, recovers.
    let mut asst2 = user_msg(&r2.content);
    asst2.role = MessageRole::Assistant;
    asst2.provider_state = r2.provider_state.clone();
    let turn3_msgs = vec![
        user_msg("first"),
        asst1,
        user_msg("second"),
        asst2,
        user_msg("third"),
    ];
    let req3 = ProviderRequest {
        id: "req_3",
        messages: &turn3_msgs,
        ..req1
    };
    let mut events3 = Vec::new();
    let r3 = adapter
        .stream_async(&req3, |ev| events3.push(ev))
        .await
        .unwrap();
    assert_eq!(r3.content, "answer resp_recovered");
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 2);
    assert!(
        events3
            .iter()
            .any(|ev| matches!(ev, ProviderStreamEvent::AttemptDiscarded { attempt: 1 }))
    );

    // Inspect wire payloads:
    // [0] prewarm(first), [1] generate(warm_1_1, input:[]), [2] generate(resp_turn1, input:[second]),
    // [3] generate(resp_turn2, input:[third]) -> not_found, [4] prewarm(full context, no previous_response_id),
    // [5] generate(warm_2_5, input:[])
    let sent = server.ws_requests.lock().unwrap().clone();
    assert_eq!(sent.len(), 6);
    assert_eq!(sent[0]["generate"], false);
    assert!(sent[0].get("stream").is_none());
    assert_eq!(sent[1]["previous_response_id"], "warm_1_1");
    assert_eq!(sent[1]["input"], json!([]));
    assert_eq!(sent[2]["previous_response_id"], "resp_turn1");
    assert_eq!(
        sent[2]["input"],
        json!([{ "role": "user", "content": "second" }])
    );
    assert_eq!(sent[4]["generate"], false);
    assert!(sent[4].get("previous_response_id").is_none());
    assert!(sent[4]["input"].as_array().unwrap().len() >= 3);

    close_provider_session(session_id);
}

#[tokio::test]
async fn codex_beta_ws_fingerprint_headers_fail_closed_annotation_and_http_downgrade() {
    let session_ann = "ws-codex-beta-ann-test";
    let server_ann = DualServer::start(
        Arc::new(|_conn_id, payload| {
            if payload.get("generate").and_then(Value::as_bool) == Some(false) {
                return WsReply::Frames(vec![completed_event("warm_beta", "", 5, 0)]);
            }
            WsReply::Frames(vec![
                json!({ "type": "response.created", "response": { "id": "resp_ann" } }),
                json!({
                    "type": "response.output_text.annotation.added",
                    "annotation": { "type": "url_citation", "url": "https://example.com", "title": "Ex" }
                }),
                completed_event("resp_ann", "text", 5, 5),
            ])
        }),
        None,
    )
    .await;

    let adapter_ann = ws_adapter(
        &server_ann.base_url,
        "sk-beta-key",
        ResponsesProfile::CodexBeta20260206,
        session_ann,
    );
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let msgs = vec![user_msg("beta")];
    let req = ProviderRequest {
        id: "req_beta",
        model: &model,
        system: &[],
        messages: &msgs,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: true,
        project_root: None,
        cancel: None,
        on_retry: None,
    };

    // 1. codex-beta fails closed on annotation.added (even url_citation) & sends exact beta headers + stream:true.
    let err = adapter_ann.stream_async(&req, |_| {}).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::MalformedResponse);
    assert!(err.message.contains("Unsupported semantic Responses event"));

    let headers = server_ann.ws_headers.lock().unwrap()[0].clone();
    assert_eq!(
        headers.get("openai-beta").map(String::as_str),
        Some("responses_websockets=2026-02-06")
    );
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer sk-beta-key")
    );
    assert!(
        headers
            .get("user-agent")
            .is_some_and(|ua| ua.starts_with("prism-vesicle/"))
    );
    assert!(!headers.keys().any(|k| k.starts_with("x-codex")));

    let beta_sent = server_ann.ws_requests.lock().unwrap().clone();
    assert_eq!(beta_sent[1]["stream"], true);
    assert_eq!(
        beta_sent[1]["stream_options"],
        json!({ "include_obfuscation": false })
    );
    assert!(beta_sent[1].get("tools").is_none());
    close_provider_session(session_ann);

    // 2. Five WS retries (6 WS attempts total) -> permanent active-session HTTP downgrade preserving prewarm usage.
    let session_fb = "ws-codex-beta-downgrade-test";
    let server_fb = DualServer::start(
        Arc::new(|conn_id, payload| {
            if payload.get("generate").and_then(Value::as_bool) == Some(false) {
                return WsReply::Frames(vec![completed_event(
                    &format!("warm_fb_{conn_id}"),
                    "",
                    10,
                    0,
                )]);
            }
            // Drop socket after function_call candidate without response.completed -> never commits!
            WsReply::FramesThenClose(vec![json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "type": "function_call",
                    "call_id": "call_discarded",
                    "name": "write_file",
                    "arguments": "{}"
                }
            })])
        }),
        Some(vec![completed_event("http_fallback", "http ok", 4, 1)]),
    )
    .await;

    let adapter_fb = ws_adapter(
        &server_fb.base_url,
        "sk-beta-key",
        ResponsesProfile::CodexBeta20260206,
        session_fb,
    );
    let mut events_fb = Vec::new();
    let resp_fb = adapter_fb
        .stream_async(&req, |ev| events_fb.push(ev))
        .await
        .expect("HTTP downgrade succeeds");
    assert_eq!(resp_fb.content, "http ok");
    assert!(resp_fb.tool_calls.is_empty());
    assert_eq!(server_fb.ws_connections.load(Ordering::SeqCst), 6);
    assert_eq!(server_fb.http_requests.lock().unwrap().len(), 1);
    assert_eq!(
        events_fb
            .iter()
            .filter(|ev| matches!(ev, ProviderStreamEvent::AttemptDiscarded { .. }))
            .count(),
        6
    );
    assert!(
        !events_fb
            .iter()
            .any(|ev| matches!(ev, ProviderStreamEvent::ToolCallCandidate { .. }))
    );
    // Prewarm usage across 6 attempts (6 * 10 = 60) + HTTP fallback (4) = 64 input tokens.
    assert_eq!(resp_fb.usage.as_ref().unwrap().input_tokens, Some(64.0));

    // Subsequent turn goes straight to HTTP without opening another WS connection.
    let resp_next = adapter_fb.stream_async(&req, |_| {}).await.unwrap();
    assert_eq!(resp_next.content, "http ok");
    assert_eq!(server_fb.ws_connections.load(Ordering::SeqCst), 6);
    assert_eq!(server_fb.http_requests.lock().unwrap().len(), 2);

    close_provider_session(session_fb);
}

#[tokio::test]
async fn ws_cancellation_one_in_flight_owner_change_and_secret_redaction() {
    let secret = "sk-ws-top-secret-4242";
    let session_cancel = "ws-cancel-secret-test";

    // 1. Mid-flight cancellation aborts immediately without retry; error frames redact API key.
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_c = call_count.clone();
    let server = DualServer::start(
        Arc::new(move |_conn_id, _payload| {
            let n = call_count_c.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                WsReply::Hang(Duration::from_secs(5))
            } else {
                WsReply::Frames(vec![json!({
                    "type": "response.failed",
                    "response": {
                        "id": "resp_err",
                        "status": "failed",
                        "error": {
                            "code": "invalid_prompt",
                            "message": format!("bad key Bearer {secret}")
                        }
                    }
                })])
            }
        }),
        None,
    )
    .await;

    let adapter = ws_adapter(
        &server.base_url,
        secret,
        ResponsesProfile::OpenAiPublic,
        session_cancel,
    );
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let msgs = vec![user_msg("cancel me")];
    let cancel = CancelToken::new();
    let cancel_trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_trigger.cancel();
    });
    let req_cancel = ProviderRequest {
        id: "req_cancel",
        model: &model,
        system: &[],
        messages: &msgs,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: Some(&cancel),
        on_retry: None,
    };
    let mut events = Vec::new();
    let err_cancel = adapter
        .stream_async(&req_cancel, |ev| events.push(ev))
        .await
        .unwrap_err();
    assert_eq!(err_cancel.kind, ProviderErrorKind::Cancelled);
    assert!(events.is_empty());
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 1);

    // 2. Non-retryable WS error redacts secret.
    let req_err = ProviderRequest {
        cancel: None,
        ..req_cancel
    };
    let err_secret = adapter.stream_async(&req_err, |_| {}).await.unwrap_err();
    assert!(!err_secret.message.contains(secret));
    assert!(err_secret.message.contains("[REDACTED]"));

    // 3. One in-flight enforcement & owner-change teardown.
    let session_inflight = "ws-one-inflight-owner-test";
    let hang_server =
        DualServer::start(Arc::new(|_, _| WsReply::Hang(Duration::from_secs(5))), None).await;
    let opts_a = SessionSocketOptions {
        session_id: session_inflight.into(),
        owner: "owner-a".into(),
        base_url: hang_server.base_url.clone(),
        provider_id: "openai".into(),
        headers: vec![("authorization".into(), "Bearer k".into())],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: None,
        proxy_fingerprint: None,
        tls_ca_pems: Vec::new(),
    };
    let s1 = responses_websocket_session(opts_a.clone());
    let s1_bg = s1.clone();
    let first_task = tokio::spawn(async move {
        s1_bg
            .request(&json!({ "type": "response.create" }), None, None, &[])
            .await
    });
    tokio::time::sleep(Duration::from_millis(40)).await;
    let second_err = s1
        .request(&json!({ "type": "response.create" }), None, None, &[])
        .await
        .unwrap_err();
    assert!(second_err.message.contains("only one in-flight"));

    // Changing owner replaces and closes the active session immediately.
    let opts_b = SessionSocketOptions {
        owner: "owner-b".into(),
        ..opts_a
    };
    let s2 = responses_websocket_session(opts_b);
    assert!(!Arc::ptr_eq(&s1, &s2));
    let first_res = first_task.await.unwrap();
    assert!(first_res.is_err());

    close_provider_session(session_cancel);
    close_provider_session(session_inflight);
}

#[tokio::test]
async fn sync_bridge_reuses_one_ws_across_turns_without_discards_and_rotates_cleanly() {
    let session_sync = "ws-sync-bridge-reuse-test";
    let seq = Arc::new(AtomicUsize::new(0));
    let seq_c = seq.clone();
    let server = DualServer::start(
        Arc::new(move |conn_id, payload| {
            let n = seq_c.fetch_add(1, Ordering::SeqCst) + 1;
            if payload.get("generate").and_then(Value::as_bool) == Some(false) {
                return WsReply::Frames(vec![completed_event(
                    &format!("warm_{conn_id}_{n}"),
                    "",
                    5,
                    0,
                )]);
            }
            let id = format!("resp_{conn_id}_{n}");
            WsReply::Frames(vec![completed_event(&id, &format!("ok {id}"), 2, 2)])
        }),
        None,
    )
    .await;

    // 1. Synchronous ProviderAdapter::stream across 2 turns on the same session_id
    // must reuse 1 WebSocket connection via the shared Tokio runtime with 0 discards.
    let base_url = server.base_url.clone();
    let (r1, r2, discards) = tokio::task::spawn_blocking(move || {
        let mut cfg = ProviderAdapterConfig::new(
            "openai",
            ProviderProtocol::OpenAiResponses,
            base_url,
            "sk-sync",
            "gpt-5.6",
        );
        cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
        cfg.responses_transport = Some(ResponsesTransport::WebSocket);
        cfg.session_id = Some(session_sync.to_owned());
        let mut adapter = create_core_provider_adapter(cfg).unwrap();
        let model = ModelRef {
            provider: "openai".into(),
            model: "gpt-5.6".into(),
        };

        let mut discards = 0usize;
        let run_turn = |adapter: &mut vesicle_providers::CoreProviderAdapter,
                        id: &str,
                        msgs: &[VesicleMessage],
                        discards: &mut usize| {
            let req = VesicleRequest {
                id,
                model: &model,
                system: &[],
                messages: msgs,
                tools: &[],
                generation: None,
            };
            let mut completed = None;
            for item in adapter.stream(&req).expect("streaming enabled") {
                match item.expect("turn event succeeds") {
                    ProviderStreamEvent::AttemptDiscarded { .. } => *discards += 1,
                    ProviderStreamEvent::Complete { response, .. } => completed = Some(*response),
                    _ => {}
                }
            }
            completed.expect("completed response")
        };

        let turn1_msgs = vec![user_msg("turn 1")];
        let r1 = run_turn(&mut adapter, "sync_1", &turn1_msgs, &mut discards);
        let mut asst1 = user_msg(&r1.content);
        asst1.role = MessageRole::Assistant;
        asst1.provider_state = r1.provider_state.clone();
        let turn2_msgs = vec![user_msg("turn 1"), asst1, user_msg("turn 2")];
        let r2 = run_turn(&mut adapter, "sync_2", &turn2_msgs, &mut discards);
        (r1, r2, discards)
    })
    .await
    .unwrap();

    assert_eq!(r1.content, "ok resp_1_2");
    assert_eq!(r2.content, "ok resp_1_3");
    assert_eq!(discards, 0);
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 1);
    close_provider_session(session_sync);

    // 2. Socket rotation closes expired socket, clears continuation, opens socket #2, and prewarms full context.
    let session_rot = "ws-rotation-test";
    let rot_adapter = ws_adapter(
        &server.base_url,
        "sk-rot",
        ResponsesProfile::OpenAiPublic,
        session_rot,
    )
    .with_ws_rotate_after(Duration::from_millis(40));
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let turn1_msgs = vec![user_msg("before rotation")];
    let req1 = ProviderRequest {
        id: "rot_1",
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
    let rot_r1 = rot_adapter.stream_async(&req1, |_| {}).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    let mut rot_asst1 = user_msg(&rot_r1.content);
    rot_asst1.role = MessageRole::Assistant;
    rot_asst1.provider_state = rot_r1.provider_state.clone();
    let turn2_msgs = vec![
        user_msg("before rotation"),
        rot_asst1,
        user_msg("after rotation"),
    ];
    let req2 = ProviderRequest {
        id: "rot_2",
        messages: &turn2_msgs,
        ..req1
    };
    let mut rot_events = Vec::new();
    let rot_r2 = rot_adapter
        .stream_async(&req2, |ev| rot_events.push(ev))
        .await
        .unwrap();
    assert!(rot_r2.content.starts_with("ok resp_3_"));
    assert!(
        !rot_events
            .iter()
            .any(|ev| matches!(ev, ProviderStreamEvent::AttemptDiscarded { .. }))
    );
    // Socket #1 was sync_bridge, #2 was rot turn 1, #3 was rotated rot turn 2.
    assert_eq!(server.ws_connections.load(Ordering::SeqCst), 3);
    let sent = server.ws_requests.lock().unwrap().clone();
    let prewarm_after_rot = &sent[sent.len() - 2];
    assert_eq!(prewarm_after_rot["generate"], false);
    assert!(prewarm_after_rot.get("previous_response_id").is_none());
    assert!(prewarm_after_rot["input"].as_array().unwrap().len() >= 3);
    close_provider_session(session_rot);
}

#[tokio::test]
async fn ws_proxy_fails_closed_without_direct_bypass_or_credential_leak_and_handles_idle_lifecycle()
{
    // 1. Proxied WebSocket must fail closed with proxy_connect_failed, 0 direct connections,
    // redacted Debug output, and distinct proxy_fingerprint per proxy URL.
    let direct_server = DualServer::start(
        Arc::new(|_, _| WsReply::Frames(vec![completed_event("direct", "should not run", 1, 1)])),
        None,
    )
    .await;
    let proxy_url = "http://proxyuser:proxypass@127.0.0.1:9999";
    let session_proxy = "ws-proxy-fail-closed-test";
    let mut proxy_cfg = ProviderAdapterConfig::new(
        "openai",
        ProviderProtocol::OpenAiResponses,
        &direct_server.base_url,
        "sk-proxy-secret",
        "gpt-5.6",
    );
    proxy_cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    proxy_cfg.responses_transport = Some(ResponsesTransport::WebSocket);
    proxy_cfg.session_id = Some(session_proxy.to_owned());
    proxy_cfg.proxy_url = Some(proxy_url.to_owned());

    let opts_debug = format!(
        "{:?}",
        SessionSocketOptions {
            session_id: session_proxy.into(),
            owner: "o".into(),
            base_url: direct_server.base_url.clone(),
            provider_id: "openai".into(),
            headers: vec![("authorization".into(), "Bearer sk-proxy-secret".into())],
            request_timeout: Duration::from_secs(5),
            rotate_after: DEFAULT_WS_ROTATE_AFTER,
            proxy_url: Some(proxy_url.into()),
            proxy_fingerprint: Some("sha256:abc".into()),
            tls_ca_pems: Vec::new(),
        }
    );
    assert!(!opts_debug.contains("sk-proxy-secret"));
    assert!(!opts_debug.contains("proxyuser"));
    assert!(!opts_debug.contains("proxypass"));
    assert!(!opts_debug.contains("127.0.0.1:9999"));
    assert!(opts_debug.contains("proxy_configured: true"));

    let session_a = responses_websocket_session(SessionSocketOptions {
        session_id: session_proxy.into(),
        owner: "o".into(),
        base_url: direct_server.base_url.clone(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: Some(proxy_url.into()),
        proxy_fingerprint: Some("sha256:proxy-a".into()),
        tls_ca_pems: Vec::new(),
    });
    let proxy_err = session_a
        .request(
            &json!({ "type": "response.create" }),
            None,
            None,
            &["sk-proxy-secret"],
        )
        .await
        .unwrap_err();
    assert_eq!(proxy_err.code.as_deref(), Some("proxy_connect_failed"));
    assert!(!proxy_err.message.contains("proxyuser"));
    assert!(!proxy_err.message.contains("proxypass"));
    assert!(!proxy_err.message.contains("127.0.0.1:9999"));
    assert_eq!(direct_server.ws_connections.load(Ordering::SeqCst), 0);

    // Distinct proxy fingerprint replaces the session instance.
    let session_b = responses_websocket_session(SessionSocketOptions {
        session_id: session_proxy.into(),
        owner: "o".into(),
        base_url: direct_server.base_url.clone(),
        provider_id: "openai".into(),
        headers: vec![],
        request_timeout: Duration::from_secs(5),
        rotate_after: DEFAULT_WS_ROTATE_AFTER,
        proxy_url: Some("http://other:secret@127.0.0.1:9998".into()),
        proxy_fingerprint: Some("sha256:proxy-b".into()),
        tls_ca_pems: Vec::new(),
    });
    assert!(!Arc::ptr_eq(&session_a, &session_b));
    close_provider_session(session_proxy);

    // 2. Idle keepalive Ping + server-initiated idle Close between turns (S2):
    // Custom loopback WS server answers Turn 1, sends an idle Ping (verifying Pong!),
    // then closes idle socket before Turn 2; Turn 2 must detect the dead socket cleanly
    // in prepare_for_request and prewarm on socket #2 with ZERO AttemptDiscarded!
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let pong_received = Arc::new(AtomicUsize::new(0));
    let pong_c = pong_received.clone();
    let idle_conns = Arc::new(AtomicUsize::new(0));
    let idle_conns_c = idle_conns.clone();
    let idle_task = tokio::spawn(async move {
        // Connection 1: prewarm + Turn 1, then send Ping -> await Pong -> send Close!
        if let Ok((stream, _)) = listener.accept().await {
            idle_conns_c.fetch_add(1, Ordering::SeqCst);
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for step in 0..2 {
                let Some(Ok(Message::Text(_))) = ws.next().await else {
                    return;
                };
                let ev = if step == 0 {
                    completed_event("warm_idle_1", "", 1, 0)
                } else {
                    completed_event("resp_idle_1", "idle turn 1", 1, 1)
                };
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }
            // Idle phase: send Ping, expect Pong from idle watcher, then close socket.
            ws.send(Message::Ping(b"keepalive".to_vec().into()))
                .await
                .unwrap();
            if let Some(Ok(Message::Pong(data))) = ws.next().await
                && data.as_ref() == b"keepalive"
            {
                pong_c.fetch_add(1, Ordering::SeqCst);
            }
            let _ = ws.close(None).await;
        }
        // Connection 2: Turn 2 after idle close -> full prewarm + generate.
        if let Ok((stream, _)) = listener.accept().await {
            idle_conns_c.fetch_add(1, Ordering::SeqCst);
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            for step in 0..2 {
                let Some(Ok(Message::Text(_))) = ws.next().await else {
                    return;
                };
                let ev = if step == 0 {
                    completed_event("warm_idle_2", "", 1, 0)
                } else {
                    completed_event("resp_idle_2", "idle turn 2", 1, 1)
                };
                ws.send(Message::Text(ev.to_string().into())).await.unwrap();
            }
        }
    });

    let session_idle = "ws-idle-ping-close-test";
    let idle_adapter = ws_adapter(
        &format!("http://127.0.0.1:{port}/v1"),
        "sk-idle",
        ResponsesProfile::OpenAiPublic,
        session_idle,
    );
    let model = ModelRef {
        provider: "openai".into(),
        model: "gpt-5.6".into(),
    };
    let t1_msgs = vec![user_msg("one")];
    let req1 = ProviderRequest {
        id: "idle_1",
        model: &model,
        system: &[],
        messages: &t1_msgs,
        tools: &[],
        generation: None,
        reasoning_tier: None,
        web_search: false,
        project_root: None,
        cancel: None,
        on_retry: None,
    };
    let r1 = idle_adapter.stream_async(&req1, |_| {}).await.unwrap();
    assert_eq!(r1.content, "idle turn 1");

    // Wait briefly for the idle watcher to answer Ping and process the server Close.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(pong_received.load(Ordering::SeqCst), 1);

    let mut asst1 = user_msg(&r1.content);
    asst1.role = MessageRole::Assistant;
    asst1.provider_state = r1.provider_state.clone();
    let t2_msgs = vec![user_msg("one"), asst1, user_msg("two")];
    let req2 = ProviderRequest {
        id: "idle_2",
        messages: &t2_msgs,
        ..req1
    };
    let mut t2_events = Vec::new();
    let r2 = idle_adapter
        .stream_async(&req2, |ev| t2_events.push(ev))
        .await
        .unwrap();
    assert_eq!(r2.content, "idle turn 2");
    assert_eq!(idle_conns.load(Ordering::SeqCst), 2);
    assert!(
        !t2_events
            .iter()
            .any(|ev| matches!(ev, ProviderStreamEvent::AttemptDiscarded { .. }))
    );

    close_provider_session(session_idle);
    let _ = idle_task.await;
}
