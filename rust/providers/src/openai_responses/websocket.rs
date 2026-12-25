//! Session-scoped WebSocket transport for OpenAI Responses (`openai-public` and
//! `codex-beta-2026-02-06`) matching `src/providers/openai-responses/websocket.ts`.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{
        Message,
        client::IntoClientRequest,
        http::{HeaderName, HeaderValue},
        protocol::WebSocketConfig,
    },
};
use url::Url;

use crate::{
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    types::CancelToken,
};

/// Rotate before the public 60-minute WebSocket connection limit.
pub const DEFAULT_WS_ROTATE_AFTER: Duration = Duration::from_secs(55 * 60);
pub const DEFAULT_WS_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct SessionSocketOptions {
    pub session_id: String,
    pub owner: String,
    pub base_url: String,
    pub provider_id: String,
    pub headers: Vec<(String, String)>,
    pub request_timeout: Duration,
    pub rotate_after: Duration,
    /// Runtime-only proxy hook; Slice 3 wires HTTP CONNECT WebSocket tunneling here.
    pub proxy_url: Option<String>,
    pub proxy_fingerprint: Option<String>,
}

struct LiveSocket {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    opened_at: Instant,
    runtime_id: tokio::runtime::Id,
}

struct SessionMeta {
    last_response_id: Option<String>,
    prewarm_required: bool,
    unavailable: bool,
    close_token: CancelToken,
    close_reason: Option<String>,
}

impl Default for SessionMeta {
    fn default() -> Self {
        Self {
            last_response_id: None,
            prewarm_required: true,
            unavailable: false,
            close_token: CancelToken::new(),
            close_reason: None,
        }
    }
}

pub struct ResponsesWebSocketSession {
    options: SessionSocketOptions,
    meta: StdMutex<SessionMeta>,
    in_flight: AtomicBool,
    conn: tokio::sync::Mutex<Option<LiveSocket>>,
}

struct InFlightGuard<'a>(&'a AtomicBool);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl ResponsesWebSocketSession {
    fn new(options: SessionSocketOptions) -> Self {
        Self {
            options,
            meta: StdMutex::new(SessionMeta::default()),
            in_flight: AtomicBool::new(false),
            conn: tokio::sync::Mutex::new(None),
        }
    }

    pub fn matches(&self, options: &SessionSocketOptions) -> bool {
        self.options.session_id == options.session_id
            && self.options.owner == options.owner
            && self.options.headers == options.headers
            && self.options.request_timeout == options.request_timeout
            && self.options.rotate_after == options.rotate_after
            && self.options.proxy_fingerprint == options.proxy_fingerprint
    }

    pub fn is_unavailable(&self) -> bool {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unavailable
    }

    pub fn last_response_id(&self) -> Option<String> {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_response_id
            .clone()
    }

    pub fn needs_prewarm(&self) -> bool {
        self.meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .prewarm_required
    }

    pub fn clear_continuation(&self) {
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.last_response_id = None;
        meta.prewarm_required = true;
    }

    pub fn mark_completed(&self, response_id: Option<&str>) {
        let has_live_socket = self
            .conn
            .try_lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false);
        let Some(id) = response_id.filter(|v| !v.is_empty()) else {
            self.clear_continuation();
            return;
        };
        if !has_live_socket {
            self.clear_continuation();
            return;
        }
        let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
        meta.last_response_id = Some(id.to_owned());
        meta.prewarm_required = false;
    }

    pub fn disable(&self) {
        {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.unavailable = true;
        }
        self.close("HTTP downgrade");
    }

    pub fn reset_connection(&self, reason: &str) {
        self.close(reason);
    }

    pub fn close(&self, reason: &str) {
        {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.last_response_id = None;
            meta.prewarm_required = true;
            meta.close_reason = Some(reason.to_owned());
            meta.close_token.cancel();
            meta.close_token = CancelToken::new();
        }
        if let Ok(mut guard) = self.conn.try_lock() {
            *guard = None;
        }
    }

    /// Rotate an idle socket if it has reached the pre-60-minute lifetime bound.
    pub async fn prepare_for_request(&self) {
        let expired = {
            let guard = self.conn.lock().await;
            guard
                .as_ref()
                .is_some_and(|live| live.opened_at.elapsed() >= self.options.rotate_after)
        };
        if expired {
            let mut guard = self.conn.lock().await;
            if let Some(mut live) = guard.take() {
                let _ = live.stream.close(None).await;
            }
            drop(guard);
            self.clear_continuation();
        }
    }

    /// Send one `response.create` frame and collect raw JSON event frames until
    /// a terminal event (`response.completed`, `response.failed`,
    /// `response.incomplete`, or `error`) arrives.
    pub async fn request(
        &self,
        message: &Value,
        cancel: Option<&CancelToken>,
        expected_response_id: Option<&str>,
        secrets: &[&str],
    ) -> Result<Vec<String>, ProviderError> {
        if self.is_unavailable() {
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Responses WebSocket is disabled for this session after retry exhaustion.",
            )
            .with_provider(&self.options.provider_id)
            .with_retryable(false));
        }

        if self
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Responses WebSocket permits only one in-flight response per session.",
            )
            .with_provider(&self.options.provider_id)
            .with_retryable(true));
        }
        let _guard = InFlightGuard(&self.in_flight);

        self.prepare_for_request().await;

        let close_token = {
            let mut meta = self.meta.lock().unwrap_or_else(|e| e.into_inner());
            meta.close_reason = None;
            meta.close_token.clone()
        };

        let current_runtime = tokio::runtime::Handle::current().id();
        let mut conn_guard = self.conn.lock().await;
        if conn_guard
            .as_ref()
            .is_some_and(|live| live.runtime_id != current_runtime)
        {
            *conn_guard = None;
            self.clear_continuation();
        }
        if conn_guard.is_none() {
            let stream = self
                .connect_websocket_stream(cancel, &close_token, secrets)
                .await?;
            *conn_guard = Some(LiveSocket {
                stream,
                opened_at: Instant::now(),
                runtime_id: current_runtime,
            });
        }

        if let Some(expected) = expected_response_id
            && self.last_response_id().as_deref() != Some(expected)
        {
            *conn_guard = None;
            self.clear_continuation();
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Responses WebSocket continuation changed before request dispatch.",
            )
            .with_provider(&self.options.provider_id)
            .with_retryable(true));
        }

        let payload = serde_json::to_string(message).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!("Failed to serialize Responses WebSocket request: {err}"),
            )
            .with_provider(&self.options.provider_id)
        })?;

        let live = conn_guard.as_mut().expect("connected above");
        let result = receive_terminal(
            &mut live.stream,
            payload,
            cancel,
            &close_token,
            &self.options.provider_id,
            self.options.request_timeout,
            secrets,
        )
        .await;

        match result {
            Ok(frames) => Ok(frames),
            Err(err) => {
                if let Some(mut dropped) = conn_guard.take() {
                    let _ = dropped.stream.close(None).await;
                }
                self.clear_continuation();
                Err(err)
            }
        }
    }

    /// Connect the WebSocket stream (clean Slice 3 seam for HTTP CONNECT WS proxy).
    async fn connect_websocket_stream(
        &self,
        cancel: Option<&CancelToken>,
        close_token: &CancelToken,
        secrets: &[&str],
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, ProviderError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(ProviderError::cancelled(Some(&self.options.provider_id)));
        }
        if close_token.is_cancelled() {
            return Err(self.closed_before_opening_error());
        }
        if self.options.proxy_url.is_some() {
            // Never silently bypass a configured proxy; Slice 3 plugs HTTP CONNECT here.
            return Err(ProviderError::new(
                ProviderErrorKind::NetworkError,
                "Provider proxy connection failed.",
            )
            .with_provider(&self.options.provider_id)
            .with_code("proxy_connect_failed")
            .with_retryable(true));
        }

        let _ = rustls::crypto::ring::default_provider().install_default();
        let ws_url = responses_websocket_url(&self.options.base_url)?;
        let mut req = ws_url.as_str().into_client_request().map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!(
                    "Invalid Responses WebSocket URL: {}",
                    redact_secrets(&err.to_string(), secrets)
                ),
            )
            .with_provider(&self.options.provider_id)
        })?;

        for (name, value) in &self.options.headers {
            let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    format!("Invalid WebSocket header name: {name}."),
                )
                .with_provider(&self.options.provider_id)
            })?;
            let mut header_val = HeaderValue::from_str(value).map_err(|_| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    format!("Invalid WebSocket header value for {name}."),
                )
                .with_provider(&self.options.provider_id)
            })?;
            if name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-api-key")
            {
                header_val.set_sensitive(true);
            }
            req.headers_mut().insert(header_name, header_val);
        }

        let ws_config = WebSocketConfig::default()
            .max_frame_size(Some(MAX_WS_MESSAGE_BYTES))
            .max_message_size(Some(MAX_WS_MESSAGE_BYTES));

        let connect_fut = tokio::time::timeout(
            self.options.request_timeout,
            connect_async_with_config(req, Some(ws_config), true),
        );

        let outcome = match cancel {
            Some(user_cancel) => {
                tokio::select! {
                    biased;
                    _ = user_cancel.cancelled() => {
                        return Err(ProviderError::cancelled(Some(&self.options.provider_id)));
                    }
                    _ = close_token.cancelled() => {
                        return Err(self.closed_before_opening_error());
                    }
                    res = connect_fut => res,
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = close_token.cancelled() => {
                        return Err(self.closed_before_opening_error());
                    }
                    res = connect_fut => res,
                }
            }
        };

        match outcome {
            Ok(Ok((stream, _response))) => Ok(stream),
            Ok(Err(err)) => {
                let detail = redact_secrets(&err.to_string(), secrets);
                Err(ProviderError::new(
                    ProviderErrorKind::StreamError,
                    format!("Responses WebSocket connection failed before opening: {detail}"),
                )
                .with_provider(&self.options.provider_id)
                .with_retryable(true))
            }
            Err(_) => Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Responses WebSocket timed out before opening.",
            )
            .with_provider(&self.options.provider_id)
            .with_retryable(true)),
        }
    }

    fn closed_before_opening_error(&self) -> ProviderError {
        let reason = self
            .meta
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close_reason
            .clone()
            .unwrap_or_else(|| "session closed".to_owned());
        ProviderError::new(
            ProviderErrorKind::StreamError,
            format!("Responses WebSocket connection closed before opening: {reason}."),
        )
        .with_provider(&self.options.provider_id)
        .with_retryable(true)
    }
}

async fn receive_terminal(
    stream: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    payload: String,
    cancel: Option<&CancelToken>,
    close_token: &CancelToken,
    provider_id: &str,
    timeout: Duration,
    secrets: &[&str],
) -> Result<Vec<String>, ProviderError> {
    let work = async {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(ProviderError::cancelled(Some(provider_id)));
        }
        if close_token.is_cancelled() {
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Responses WebSocket closed before a terminal event.",
            )
            .with_provider(provider_id)
            .with_retryable(true));
        }

        let send_res = match cancel {
            Some(user_cancel) => {
                tokio::select! {
                    biased;
                    _ = user_cancel.cancelled() => {
                        return Err(ProviderError::cancelled(Some(provider_id)));
                    }
                    _ = close_token.cancelled() => {
                        return Err(ProviderError::new(
                            ProviderErrorKind::StreamError,
                            "Responses WebSocket closed before a terminal event.",
                        )
                        .with_provider(provider_id)
                        .with_retryable(true));
                    }
                    res = stream.send(Message::Text(payload.into())) => res,
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = close_token.cancelled() => {
                        return Err(ProviderError::new(
                            ProviderErrorKind::StreamError,
                            "Responses WebSocket closed before a terminal event.",
                        )
                        .with_provider(provider_id)
                        .with_retryable(true));
                    }
                    res = stream.send(Message::Text(payload.into())) => res,
                }
            }
        };
        if let Err(err) = send_res {
            let detail = redact_secrets(&err.to_string(), secrets);
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                format!("Responses WebSocket failed while sending a request: {detail}"),
            )
            .with_provider(provider_id)
            .with_retryable(true));
        }

        let mut payloads = Vec::new();
        loop {
            let next_frame = match cancel {
                Some(user_cancel) => {
                    tokio::select! {
                        biased;
                        _ = user_cancel.cancelled() => {
                            return Err(ProviderError::cancelled(Some(provider_id)));
                        }
                        _ = close_token.cancelled() => {
                            return Err(ProviderError::new(
                                ProviderErrorKind::StreamError,
                                "Responses WebSocket closed before a terminal event.",
                            )
                            .with_provider(provider_id)
                            .with_retryable(true));
                        }
                        frame = stream.next() => frame,
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        _ = close_token.cancelled() => {
                            return Err(ProviderError::new(
                                ProviderErrorKind::StreamError,
                                "Responses WebSocket closed before a terminal event.",
                            )
                            .with_provider(provider_id)
                            .with_retryable(true));
                        }
                        frame = stream.next() => frame,
                    }
                }
            };

            match next_frame {
                Some(Ok(Message::Text(text))) => {
                    let parsed: Value = serde_json::from_str(&text).map_err(|_| {
                        ProviderError::new(
                            ProviderErrorKind::MalformedResponse,
                            "Responses WebSocket delivered invalid JSON.",
                        )
                        .with_provider(provider_id)
                    })?;
                    let event_type = parsed.get("type").and_then(Value::as_str);
                    payloads.push(text.to_string());
                    if matches!(
                        event_type,
                        Some(
                            "response.completed"
                                | "response.failed"
                                | "response.incomplete"
                                | "error"
                        )
                    ) {
                        return Ok(payloads);
                    }
                }
                Some(Ok(Message::Ping(data))) => {
                    if let Err(err) = stream.send(Message::Pong(data)).await {
                        let detail = redact_secrets(&err.to_string(), secrets);
                        return Err(ProviderError::new(
                            ProviderErrorKind::StreamError,
                            format!("Responses WebSocket failed before a terminal event: {detail}"),
                        )
                        .with_provider(provider_id)
                        .with_retryable(true));
                    }
                }
                Some(Ok(Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::StreamError,
                        "Responses WebSocket closed before a terminal event.",
                    )
                    .with_provider(provider_id)
                    .with_retryable(true));
                }
                Some(Ok(_)) => {
                    return Err(ProviderError::new(
                        ProviderErrorKind::MalformedResponse,
                        "Responses WebSocket delivered an unexpected non-text frame.",
                    )
                    .with_provider(provider_id));
                }
                Some(Err(err)) => {
                    let detail = redact_secrets(&err.to_string(), secrets);
                    return Err(ProviderError::new(
                        ProviderErrorKind::StreamError,
                        format!("Responses WebSocket failed before a terminal event: {detail}"),
                    )
                    .with_provider(provider_id)
                    .with_retryable(true));
                }
            }
        }
    };

    tokio::time::timeout(timeout, work).await.map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::StreamError,
            "Responses WebSocket timed out before a terminal event.",
        )
        .with_provider(provider_id)
        .with_retryable(true)
    })?
}

fn registry() -> &'static StdMutex<HashMap<String, Arc<ResponsesWebSocketSession>>> {
    static SESSIONS: OnceLock<StdMutex<HashMap<String, Arc<ResponsesWebSocketSession>>>> =
        OnceLock::new();
    SESSIONS.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Obtain or replace the process-owned WebSocket session for `options.session_id`.
/// Any owner/header/timeout/proxy change closes the previous session immediately.
pub fn responses_websocket_session(
    options: SessionSocketOptions,
) -> Arc<ResponsesWebSocketSession> {
    let mut map = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&options.session_id)
        && existing.matches(&options)
    {
        return existing.clone();
    }
    if let Some(previous) = map.remove(&options.session_id) {
        previous.close("provider owner changed");
    }
    let session_id = options.session_id.clone();
    let created = Arc::new(ResponsesWebSocketSession::new(options));
    map.insert(session_id, created.clone());
    created
}

pub fn close_responses_websocket_session(session_id: &str) {
    let removed = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id);
    if let Some(session) = removed {
        session.close("session close");
    }
}

/// Standalone/inline compaction starts a new remote chain on the existing socket.
pub fn invalidate_responses_websocket_continuation(session_id: &str) {
    let session = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned();
    if let Some(session) = session {
        session.clear_continuation();
    }
}

pub fn close_all_responses_websocket_sessions() {
    let drained: Vec<Arc<ResponsesWebSocketSession>> = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .drain()
        .map(|(_, session)| session)
        .collect();
    for session in drained {
        session.close("host shutdown");
    }
}

/// Convert an HTTP(S) base URL to its `/responses` WebSocket URL (`ws:`/`wss:`),
/// stripping query parameters and fragments.
pub fn responses_websocket_url(base_url: &str) -> Result<String, ProviderError> {
    let mut parsed = Url::parse(base_url).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "OpenAI Responses base URL must be a valid URL.",
        )
    })?;
    let ws_scheme = match parsed.scheme() {
        "https" => "wss",
        "http" => "ws",
        "wss" => "wss",
        "ws" => "ws",
        _ => {
            return Err(ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "OpenAI Responses base URL must use http:// or https://.",
            ));
        }
    };
    parsed.set_scheme(ws_scheme).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "Failed to convert OpenAI Responses base URL to WebSocket scheme.",
        )
    })?;
    let clean_path = parsed.path().trim_end_matches('/');
    let next_path = if clean_path.ends_with("/responses") {
        clean_path.to_owned()
    } else if clean_path.is_empty() {
        "/responses".to_owned()
    } else {
        format!("{clean_path}/responses")
    };
    parsed.set_path(&next_path);
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}
