//! Session-scoped WebSocket transport for OpenAI Responses (`openai-public` and
//! `codex-beta-2026-02-06`) matching `src/providers/openai-responses/websocket.ts`.

use std::{
    collections::HashMap,
    fmt,
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::oneshot,
    task::JoinHandle,
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, client_async_tls_with_config,
    connect_async_tls_with_config,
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
    proxy::{ProxyScheme, build_custom_tls_config, parse_proxy_endpoint, validate_proxy_url},
    types::CancelToken,
};

/// Rotate before the public 60-minute WebSocket connection limit.
pub const DEFAULT_WS_ROTATE_AFTER: Duration = Duration::from_secs(55 * 60);
pub const DEFAULT_WS_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_WS_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_PROXY_CONNECT_HEADER_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub struct SessionSocketOptions {
    pub session_id: String,
    pub owner: String,
    pub base_url: String,
    pub provider_id: String,
    pub headers: Vec<(String, String)>,
    pub request_timeout: Duration,
    pub rotate_after: Duration,
    /// Runtime-only resolved proxy URL for HTTP CONNECT WebSocket tunneling.
    pub proxy_url: Option<String>,
    pub proxy_fingerprint: Option<String>,
    /// Test-only custom PEM root certificates; empty in production.
    pub tls_ca_pems: Vec<String>,
}

impl fmt::Debug for SessionSocketOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                if name.eq_ignore_ascii_case("authorization")
                    || name.eq_ignore_ascii_case("x-api-key")
                {
                    (name.as_str(), "<redacted>")
                } else {
                    (name.as_str(), value.as_str())
                }
            })
            .collect();
        f.debug_struct("SessionSocketOptions")
            .field("session_id", &self.session_id)
            .field("owner", &self.owner)
            .field("base_url", &self.base_url)
            .field("provider_id", &self.provider_id)
            .field("headers", &redacted_headers)
            .field("request_timeout", &self.request_timeout)
            .field("rotate_after", &self.rotate_after)
            .field("proxy_configured", &self.proxy_url.is_some())
            .field("proxy_fingerprint", &self.proxy_fingerprint)
            .field("tls_ca_count", &self.tls_ca_pems.len())
            .finish()
    }
}

struct LiveSocket {
    stream: WebSocketStream<MaybeTlsStream<TcpStream>>,
    opened_at: Instant,
    runtime_id: tokio::runtime::Id,
}

type ReclaimReply = oneshot::Sender<Option<LiveSocket>>;

/// An idle socket watched by a background task that answers keepalive Pings
/// and detects server-initiated Closes between turns.
struct ParkedSocket {
    opened_at: Instant,
    runtime_id: tokio::runtime::Id,
    reclaim_tx: Option<oneshot::Sender<ReclaimReply>>,
    handle: JoinHandle<()>,
}

impl ParkedSocket {
    fn spawn(
        mut live: LiveSocket,
        close_token: CancelToken,
        meta: Arc<StdMutex<SessionMeta>>,
    ) -> Self {
        let opened_at = live.opened_at;
        let runtime_id = live.runtime_id;
        let (reclaim_tx, mut reclaim_rx) = oneshot::channel::<ReclaimReply>();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    req = &mut reclaim_rx => {
                        match req {
                            Ok(reply_tx) => {
                                let _ = reply_tx.send(Some(live));
                            }
                            Err(_) => {
                                let _ = live.stream.close(None).await;
                            }
                        }
                        return;
                    }
                    _ = close_token.cancelled() => {
                        clear_meta_continuation(&meta);
                        let _ = live.stream.close(None).await;
                        return;
                    }
                    frame = live.stream.next() => {
                        match frame {
                            Some(Ok(Message::Ping(data))) => {
                                if live.stream.send(Message::Pong(data)).await.is_err() {
                                    clear_meta_continuation(&meta);
                                    let _ = live.stream.close(None).await;
                                    return;
                                }
                            }
                            Some(Ok(Message::Pong(_))) => {}
                            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                                clear_meta_continuation(&meta);
                                let _ = live.stream.close(None).await;
                                return;
                            }
                            Some(Ok(_)) => {}
                        }
                    }
                }
            }
        });
        Self {
            opened_at,
            runtime_id,
            reclaim_tx: Some(reclaim_tx),
            handle,
        }
    }

    fn is_alive(&self) -> bool {
        !self.handle.is_finished()
    }

    async fn reclaim(mut self) -> Option<LiveSocket> {
        let tx = self.reclaim_tx.take()?;
        let (reply_tx, reply_rx) = oneshot::channel();
        if tx.send(reply_tx).is_err() {
            let _ = self.handle.await;
            return None;
        }
        let socket = reply_rx.await.ok().flatten();
        let _ = self.handle.await;
        socket
    }

    async fn close(self) {
        if let Some(mut live) = self.reclaim().await {
            let _ = live.stream.close(None).await;
        }
    }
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

fn clear_meta_continuation(meta: &StdMutex<SessionMeta>) {
    let mut guard = meta.lock().unwrap_or_else(|e| e.into_inner());
    guard.last_response_id = None;
    guard.prewarm_required = true;
}

pub struct ResponsesWebSocketSession {
    options: SessionSocketOptions,
    meta: Arc<StdMutex<SessionMeta>>,
    in_flight: AtomicBool,
    conn: tokio::sync::Mutex<Option<ParkedSocket>>,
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
            meta: Arc::new(StdMutex::new(SessionMeta::default())),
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
            && self.options.tls_ca_pems == options.tls_ca_pems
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
        clear_meta_continuation(&self.meta);
    }

    pub fn mark_completed(&self, response_id: Option<&str>) {
        let has_live_socket = self
            .conn
            .try_lock()
            .map(|guard| guard.as_ref().is_some_and(ParkedSocket::is_alive))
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
            // Dropping `ParkedSocket` drops `reclaim_tx`, waking the idle task to close the stream.
            *guard = None;
        }
    }

    /// Inspect any idle socket before continuation lookup: drop dead, expired,
    /// or cross-runtime sockets and clear continuation proactively.
    pub async fn prepare_for_request(&self) {
        let current_runtime = tokio::runtime::Handle::current().id();
        let stale = {
            let mut guard = self.conn.lock().await;
            let should_drop = guard.as_ref().is_some_and(|parked| {
                !parked.is_alive()
                    || parked.opened_at.elapsed() >= self.options.rotate_after
                    || parked.runtime_id != current_runtime
            });
            if should_drop { guard.take() } else { None }
        };
        if let Some(parked) = stale {
            parked.close().await;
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

        let mut conn_guard = self.conn.lock().await;

        // Validate continuation BEFORE reclaiming/connecting so a cleared chain
        // never opens and immediately discards a fresh socket.
        if let Some(expected) = expected_response_id
            && self.last_response_id().as_deref() != Some(expected)
        {
            if let Some(parked) = conn_guard.take() {
                parked.close().await;
            }
            self.clear_continuation();
            return Err(ProviderError::new(
                ProviderErrorKind::StreamError,
                "Responses WebSocket continuation changed before request dispatch.",
            )
            .with_provider(&self.options.provider_id)
            .with_retryable(true));
        }

        let current_runtime = tokio::runtime::Handle::current().id();
        let reclaimed = match conn_guard.take() {
            Some(parked) => parked.reclaim().await,
            None => None,
        };

        let mut live = match reclaimed {
            Some(socket)
                if socket.runtime_id == current_runtime
                    && socket.opened_at.elapsed() < self.options.rotate_after =>
            {
                socket
            }
            Some(mut stale) => {
                let _ = stale.stream.close(None).await;
                self.clear_continuation();
                if expected_response_id.is_some() {
                    return Err(ProviderError::new(
                        ProviderErrorKind::StreamError,
                        "Responses WebSocket continuation changed before request dispatch.",
                    )
                    .with_provider(&self.options.provider_id)
                    .with_retryable(true));
                }
                let stream = self
                    .connect_websocket_stream(cancel, &close_token, secrets)
                    .await?;
                LiveSocket {
                    stream,
                    opened_at: Instant::now(),
                    runtime_id: current_runtime,
                }
            }
            None => {
                if expected_response_id.is_some() {
                    self.clear_continuation();
                    return Err(ProviderError::new(
                        ProviderErrorKind::StreamError,
                        "Responses WebSocket continuation changed before request dispatch.",
                    )
                    .with_provider(&self.options.provider_id)
                    .with_retryable(true));
                }
                let stream = self
                    .connect_websocket_stream(cancel, &close_token, secrets)
                    .await?;
                LiveSocket {
                    stream,
                    opened_at: Instant::now(),
                    runtime_id: current_runtime,
                }
            }
        };

        let payload = serde_json::to_string(message).map_err(|err| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                format!("Failed to serialize Responses WebSocket request: {err}"),
            )
            .with_provider(&self.options.provider_id)
        })?;

        let result = receive_terminal(
            &mut live.stream,
            payload,
            cancel,
            &close_token,
            &self.options.provider_id,
            self.options.request_timeout,
            secrets,
            self.options.proxy_url.is_some(),
        )
        .await;

        match result {
            Ok(frames) => {
                if close_token.is_cancelled() {
                    let _ = live.stream.close(None).await;
                    self.clear_continuation();
                    return Err(ProviderError::new(
                        ProviderErrorKind::StreamError,
                        "Responses WebSocket closed before a terminal event.",
                    )
                    .with_provider(&self.options.provider_id)
                    .with_retryable(true));
                }
                *conn_guard = Some(ParkedSocket::spawn(live, close_token, self.meta.clone()));
                Ok(frames)
            }
            Err(err) => {
                let _ = live.stream.close(None).await;
                self.clear_continuation();
                Err(err)
            }
        }
    }

    /// Connect the WebSocket stream directly or through an HTTP CONNECT proxy tunnel.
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
        let custom_tls = build_custom_tls_config(&self.options.tls_ca_pems)?;
        let proxy_active = self.options.proxy_url.is_some();

        let connect_fut = tokio::time::timeout(self.options.request_timeout, async {
            if let Some(raw_proxy) = self.options.proxy_url.as_deref() {
                connect_via_http_connect_proxy(
                    raw_proxy,
                    &ws_url,
                    req,
                    ws_config,
                    custom_tls,
                    &self.options.provider_id,
                )
                .await
            } else {
                let connector = custom_tls.map(Connector::Rustls);
                connect_async_tls_with_config(req, Some(ws_config), true, connector)
                    .await
                    .map(|(stream, _)| stream)
                    .map_err(|err| {
                        let detail = redact_secrets(&err.to_string(), secrets);
                        ProviderError::new(
                            ProviderErrorKind::StreamError,
                            format!(
                                "Responses WebSocket connection failed before opening: {detail}"
                            ),
                        )
                        .with_provider(&self.options.provider_id)
                        .with_retryable(true)
                    })
            }
        });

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
            Ok(Ok(stream)) => Ok(stream),
            Ok(Err(err)) => Err(err),
            Err(_) => {
                if proxy_active {
                    Err(proxy_connect_failed(&self.options.provider_id))
                } else {
                    Err(ProviderError::new(
                        ProviderErrorKind::StreamError,
                        "Responses WebSocket timed out before opening.",
                    )
                    .with_provider(&self.options.provider_id)
                    .with_retryable(true))
                }
            }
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

async fn connect_via_http_connect_proxy(
    raw_proxy: &str,
    ws_url: &str,
    req: tokio_tungstenite::tungstenite::handshake::client::Request,
    ws_config: WebSocketConfig,
    custom_tls: Option<Arc<rustls::ClientConfig>>,
    provider_id: &str,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, ProviderError> {
    let secret_proxy =
        validate_proxy_url(raw_proxy).map_err(|err| err.with_provider(provider_id))?;
    let endpoint =
        parse_proxy_endpoint(&secret_proxy).map_err(|err| err.with_provider(provider_id))?;
    if endpoint.scheme == ProxyScheme::Https {
        // Never silently bypass an https:// proxy on the WebSocket path; fail fast
        // non-retryably so the adapter can immediately fall back to HTTP where
        // reqwest natively supports https:// proxies without burning WS retries.
        return Err(proxy_connect_failed(provider_id).with_retryable(false));
    }

    let target = Url::parse(ws_url).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "OpenAI Responses WebSocket URL must be a valid URL.",
        )
        .with_provider(provider_id)
    })?;
    let target_is_tls = target.scheme() == "wss";
    let target_host = target.host_str().filter(|h| !h.is_empty()).ok_or_else(|| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "OpenAI Responses WebSocket URL must include a host.",
        )
        .with_provider(provider_id)
    })?;
    let target_port =
        target
            .port_or_known_default()
            .unwrap_or(if target_is_tls { 443 } else { 80 });
    let authority = format!("{target_host}:{target_port}");

    let mut tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
        .await
        .map_err(|_| proxy_connect_failed(provider_id))?;
    let _ = tcp.set_nodelay(true);

    let mut connect_req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth_header) = endpoint.basic_auth_header.as_deref() {
        connect_req.push_str("Proxy-Authorization: ");
        connect_req.push_str(auth_header);
        connect_req.push_str("\r\n");
    }
    connect_req.push_str("\r\n");

    tcp.write_all(connect_req.as_bytes())
        .await
        .map_err(|_| proxy_connect_failed(provider_id))?;
    tcp.flush()
        .await
        .map_err(|_| proxy_connect_failed(provider_id))?;

    let mut header_buf = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    loop {
        let n = tcp
            .read(&mut byte)
            .await
            .map_err(|_| proxy_connect_failed(provider_id))?;
        if n == 0 {
            return Err(proxy_connect_failed(provider_id));
        }
        header_buf.push(byte[0]);
        if header_buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if header_buf.len() >= MAX_PROXY_CONNECT_HEADER_BYTES {
            return Err(proxy_connect_failed(provider_id));
        }
    }

    let status_code =
        parse_connect_status_code(&header_buf).ok_or_else(|| proxy_connect_failed(provider_id))?;
    if status_code == 407 {
        return Err(ProviderError::new(
            ProviderErrorKind::HttpError,
            "Provider proxy authentication failed.",
        )
        .with_provider(provider_id)
        .with_status(407)
        .with_code("proxy_authentication_required")
        .with_retryable(false));
    }
    if !(200..=299).contains(&status_code) {
        return Err(proxy_connect_failed(provider_id));
    }

    let connector = if target_is_tls {
        custom_tls.map(Connector::Rustls)
    } else {
        Some(Connector::Plain)
    };
    client_async_tls_with_config(req, tcp, Some(ws_config), connector)
        .await
        .map(|(stream, _)| stream)
        .map_err(|_| proxy_connect_failed(provider_id))
}

fn parse_connect_status_code(header_bytes: &[u8]) -> Option<u16> {
    let line_end = header_bytes
        .windows(2)
        .position(|w| w == b"\r\n")
        .unwrap_or(header_bytes.len());
    let status_line = std::str::from_utf8(&header_bytes[..line_end]).ok()?;
    let mut parts = status_line.split_ascii_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/1.") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

fn proxy_connect_failed(provider_id: &str) -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::NetworkError,
        "Provider proxy connection failed.",
    )
    .with_provider(provider_id)
    .with_code("proxy_connect_failed")
    .with_retryable(true)
}

#[allow(clippy::too_many_arguments)]
async fn receive_terminal(
    stream: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
    payload: String,
    cancel: Option<&CancelToken>,
    close_token: &CancelToken,
    provider_id: &str,
    timeout: Duration,
    secrets: &[&str],
    proxy_active: bool,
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
            let message = if proxy_active {
                "Provider proxy WebSocket send failed.".to_owned()
            } else {
                format!(
                    "Responses WebSocket failed while sending a request: {}",
                    redact_secrets(&err.to_string(), secrets)
                )
            };
            return Err(ProviderError::new(ProviderErrorKind::StreamError, message)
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
                        let message = if proxy_active {
                            "Provider proxy WebSocket stream failed.".to_owned()
                        } else {
                            format!(
                                "Responses WebSocket failed before a terminal event: {}",
                                redact_secrets(&err.to_string(), secrets)
                            )
                        };
                        return Err(ProviderError::new(ProviderErrorKind::StreamError, message)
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
                    let message = if proxy_active {
                        "Provider proxy WebSocket stream failed.".to_owned()
                    } else {
                        format!(
                            "Responses WebSocket failed before a terminal event: {}",
                            redact_secrets(&err.to_string(), secrets)
                        )
                    };
                    return Err(ProviderError::new(ProviderErrorKind::StreamError, message)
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
