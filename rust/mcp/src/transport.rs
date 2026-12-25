use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{StreamExt, stream::BoxStream};
use reqwest::{
    StatusCode,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue},
};
use rmcp::{
    model::{ClientJsonRpcMessage, ClientRequest, ErrorCode, RequestId, ServerJsonRpcMessage},
    transport::streamable_http_client::{
        AuthRequiredError, HttpStatusError, InsufficientScopeError, SseError, StreamableHttpClient,
        StreamableHttpError, StreamableHttpPostResponse,
    },
};
use serde_json::{Value, json};
use sse_stream::{Sse, SseStream};

use crate::types::{
    DEFAULT_TIMEOUT_SECONDS, McpError, McpFailureKind, McpServerConfig, redact_message,
};

pub(crate) const REDIRECT_REFUSED_MESSAGE: &str =
    "MCP redirect was not followed; configure the intended final endpoint explicitly.";

const MAX_REDIRECTS: usize = 10;
const MAX_TIMEOUT_SECONDS: f64 = 3600.0;
const MAX_DISCOVERY_BYTES: usize = 64 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_JSON_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_CALL_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_SSE_EVENT_BYTES: usize = 512 * 1024;

type HttpError = StreamableHttpError<reqwest::Error>;

/// Panic-free bounded conversion from user-configured timeout seconds to `Duration`.
pub(crate) fn bounded_timeout(seconds: f64) -> Duration {
    let clamped = if !seconds.is_finite() || seconds <= 0.0 {
        DEFAULT_TIMEOUT_SECONDS
    } else {
        seconds.clamp(1.0, MAX_TIMEOUT_SECONDS)
    };
    Duration::try_from_secs_f64(clamped)
        .unwrap_or(Duration::from_secs(DEFAULT_TIMEOUT_SECONDS as u64))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RequestDiag {
    pub raw_tool_result: Option<Value>,
    pub http_status: Option<u16>,
    pub redirect_refused: bool,
    pub parse_failed: bool,
}

#[derive(Clone, Default)]
pub(crate) struct TransportDiagnostics {
    by_request: Arc<Mutex<HashMap<RequestId, RequestDiag>>>,
    init_diag: Arc<Mutex<RequestDiag>>,
}

impl TransportDiagnostics {
    pub fn reset_init(&self) {
        if let Ok(mut guard) = self.init_diag.lock() {
            *guard = RequestDiag::default();
        }
    }

    pub fn take_init_diag(&self) -> RequestDiag {
        self.init_diag
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default()
    }

    pub fn take_request_diag(&self, id: &RequestId) -> RequestDiag {
        self.by_request
            .lock()
            .ok()
            .and_then(|mut map| map.remove(id))
            .unwrap_or_default()
    }

    pub fn remove_request_diag(&self, id: &RequestId) {
        if let Ok(mut map) = self.by_request.lock() {
            map.remove(id);
        }
    }

    fn update(&self, id: Option<&RequestId>, is_init: bool, f: impl Fn(&mut RequestDiag)) {
        if let Some(req_id) = id
            && let Ok(mut map) = self.by_request.lock()
        {
            f(map.entry(req_id.clone()).or_default());
        }
        if is_init && let Ok(mut guard) = self.init_diag.lock() {
            f(&mut guard);
        }
    }

    fn clear_request(&self, id: Option<&RequestId>, is_init: bool) {
        if let Some(req_id) = id
            && let Ok(mut map) = self.by_request.lock()
        {
            map.remove(req_id);
        }
        if is_init {
            self.reset_init();
        }
    }
}

#[derive(Clone)]
pub(crate) struct VesicleHttpClient {
    http: reqwest::Client,
    check_discovery: bool,
    diagnostics: TransportDiagnostics,
}

impl VesicleHttpClient {
    pub fn build(
        config: &McpServerConfig,
        check_discovery: bool,
        diagnostics: TransportDiagnostics,
    ) -> Result<Self, McpError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        validate_server_url(&config.id, &config.url)?;
        let default_headers = build_sensitive_headers(&config.id, &config.headers)?;
        let timeout = bounded_timeout(config.timeout_seconds);
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .redirect(vesicle_redirect_policy())
            .retry(reqwest::retry::never())
            .timeout(timeout)
            .default_headers(default_headers)
            .build()
            .map_err(|error| {
                McpError::classified(
                    McpFailureKind::Config,
                    format!(
                        "Failed to build HTTP client for MCP server \"{}\": {}",
                        config.id,
                        redact_message(&error.to_string())
                    ),
                )
            })?;
        Ok(Self {
            http,
            check_discovery,
            diagnostics,
        })
    }
}

pub(crate) fn validate_server_url(server_id: &str, raw_url: &str) -> Result<url::Url, McpError> {
    let parsed = url::Url::parse(raw_url).map_err(|_| {
        McpError::classified(
            McpFailureKind::Config,
            format!("MCP server \"{server_id}\" has an invalid URL."),
        )
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(McpError::classified(
            McpFailureKind::Config,
            format!("MCP server \"{server_id}\" URL must use http:// or https://."),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(McpError::classified(
            McpFailureKind::Config,
            format!("MCP server \"{server_id}\" URL must not contain credentials."),
        ));
    }
    Ok(parsed)
}

fn build_sensitive_headers(
    server_id: &str,
    headers: &BTreeMap<String, String>,
) -> Result<HeaderMap, McpError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            McpError::classified(
                McpFailureKind::Config,
                format!("MCP server \"{server_id}\" has invalid HTTP header name \"{name}\"."),
            )
        })?;
        let mut header_value = HeaderValue::from_str(value).map_err(|_| {
            McpError::classified(
                McpFailureKind::Config,
                format!("MCP server \"{server_id}\" has invalid value for header \"{name}\"."),
            )
        })?;
        header_value.set_sensitive(true);
        map.insert(header_name, header_value);
    }
    Ok(map)
}

/// Method-preserving MCP HTTP redirects (307/308) permit the same origin
/// (scheme, host, and port), plus a same-host HTTP-to-HTTPS upgrade between
/// default ports (`docs/dev/TOOLS.md`). Compares against the immediate
/// preceding hop (`previous().last()`) so multi-hop `http -> https -> http`
/// downgrades and redirects with userinfo are refused before credentials or
/// bodies reach the destination.
fn vesicle_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let Some(prev) = attempt.previous().last() else {
            return attempt.stop();
        };
        if !is_redirect_allowed(attempt.status(), prev, attempt.url()) {
            attempt.stop()
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(format!("exceeded {MAX_REDIRECTS} redirects"))
        } else {
            attempt.follow()
        }
    })
}

pub(crate) fn is_redirect_allowed(status: StatusCode, prev: &url::Url, next: &url::Url) -> bool {
    let preserves_body = matches!(
        status,
        StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
    );
    if !preserves_body {
        return false;
    }
    if !next.username().is_empty() || next.password().is_some() {
        return false;
    }
    prev.origin() == next.origin() || is_same_host_default_https_upgrade(prev, next)
}

pub(crate) fn is_same_host_default_https_upgrade(prev: &url::Url, next: &url::Url) -> bool {
    prev.scheme() == "http"
        && next.scheme() == "https"
        && prev.host_str().is_some()
        && prev.host_str() == next.host_str()
        && prev.port_or_known_default() == Some(80)
        && next.port_or_known_default() == Some(443)
}

fn media_type_matches(content_type: Option<&str>, expected: &str) -> bool {
    content_type
        .and_then(|ct| ct.split(';').next())
        .map(str::trim)
        .is_some_and(|ct| ct.eq_ignore_ascii_case(expected))
}

impl StreamableHttpClient for VesicleHttpClient {
    type Error = reqwest::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_token,
            custom_headers,
            MAX_SSE_EVENT_BYTES,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let (req_id, is_init, is_discover, is_call_tool) = match &message {
            ClientJsonRpcMessage::Request(req) => {
                let is_discover = matches!(req.request, ClientRequest::DiscoverRequest(_));
                let is_init =
                    is_discover || matches!(req.request, ClientRequest::InitializeRequest(_));
                let is_call_tool = matches!(req.request, ClientRequest::CallToolRequest(_));
                (Some(req.id.clone()), is_init, is_discover, is_call_tool)
            }
            _ => (None, false, false, false),
        };

        self.diagnostics.clear_request(req_id.as_ref(), is_init);

        if self.check_discovery && is_discover {
            return self
                .post_strict_discovery(
                    uri,
                    message,
                    req_id.as_ref(),
                    session_id,
                    auth_token,
                    custom_headers,
                )
                .await;
        }

        let mut request = self
            .http
            .post(uri.as_ref())
            .header(ACCEPT, "text/event-stream, application/json");
        if let Some(auth) = auth_token {
            request = request.bearer_auth(auth);
        }
        for (name, value) in custom_headers {
            request = request.header(name, value);
        }
        let session_was_attached = session_id.is_some();
        if let Some(session) = session_id {
            request = request.header("mcp-session-id", session.as_ref());
        }

        let response = request.json(&message).send().await?;
        let status = response.status();
        if status.is_redirection() {
            self.diagnostics.update(req_id.as_ref(), is_init, |d| {
                d.http_status = Some(status.as_u16());
                d.redirect_refused = true;
            });
            return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                REDIRECT_REFUSED_MESSAGE,
            )));
        }
        if status == StatusCode::UNAUTHORIZED {
            self.diagnostics.update(req_id.as_ref(), is_init, |d| {
                d.http_status = Some(status.as_u16());
            });
            if let Some(header) = response
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
            {
                return Err(HttpError::AuthRequired(AuthRequiredError::new(
                    header.to_owned(),
                )));
            }
            return Err(HttpError::UnexpectedServerResponse(Cow::Owned(format!(
                "HTTP {status}: authentication required"
            ))));
        }
        if status == StatusCode::FORBIDDEN {
            self.diagnostics.update(req_id.as_ref(), is_init, |d| {
                d.http_status = Some(status.as_u16());
            });
            if let Some(header) = response
                .headers()
                .get(reqwest::header::WWW_AUTHENTICATE)
                .and_then(|v| v.to_str().ok())
            {
                return Err(HttpError::InsufficientScope(InsufficientScopeError::new(
                    header.to_owned(),
                    None,
                )));
            }
            return Err(HttpError::UnexpectedServerResponse(Cow::Owned(format!(
                "HTTP {status}: forbidden"
            ))));
        }
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status == StatusCode::NOT_FOUND && session_was_attached {
            self.diagnostics.update(req_id.as_ref(), is_init, |d| {
                d.http_status = Some(status.as_u16());
            });
            return Err(HttpError::SessionExpired);
        }

        let resp_session_id = response
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let is_json = media_type_matches(content_type.as_deref(), "application/json");
        let is_sse = media_type_matches(content_type.as_deref(), "text/event-stream");

        if !status.is_success() {
            self.diagnostics.update(req_id.as_ref(), is_init, |d| {
                d.http_status = Some(status.as_u16());
            });
            if is_json
                && let Ok(body) = read_bounded_bytes(response, MAX_ERROR_BODY_BYTES).await
                && let Ok(parsed @ ServerJsonRpcMessage::Error(_)) =
                    serde_json::from_slice::<ServerJsonRpcMessage>(&body)
            {
                return Ok(StreamableHttpPostResponse::Json(parsed, resp_session_id));
            }
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                return Err(HttpStatusError::new(status.as_u16(), None).into());
            }
            return Err(HttpError::UnexpectedServerResponse(Cow::Owned(format!(
                "HTTP {status}"
            ))));
        }

        if response.content_length() == Some(0)
            && matches!(
                message,
                ClientJsonRpcMessage::Notification(_)
                    | ClientJsonRpcMessage::Response(_)
                    | ClientJsonRpcMessage::Error(_)
            )
        {
            return Ok(StreamableHttpPostResponse::Accepted);
        }

        if is_sse {
            let stream = response_to_sse_stream(response, max_sse_event_size);
            return Ok(StreamableHttpPostResponse::Sse(stream, resp_session_id));
        }

        if is_json {
            let limit = if is_call_tool {
                MAX_TOOL_CALL_RESPONSE_BYTES
            } else {
                MAX_JSON_RESPONSE_BYTES
            };
            let body = match read_bounded_bytes(response, limit).await {
                Ok(bytes) => bytes,
                Err(ReadBoundedError::TooLarge) if is_call_tool => {
                    let msg: ServerJsonRpcMessage = serde_json::from_value(json!({
                        "jsonrpc": "2.0",
                        "id": request_id_value(&message),
                        "error": {
                            "code": -32603,
                            "message": "Response exceeds 32 MiB safety bound"
                        }
                    }))
                    .map_err(|_| {
                        HttpError::UnexpectedServerResponse(Cow::Borrowed(
                            "Response exceeds 32 MiB safety bound",
                        ))
                    })?;
                    return Ok(StreamableHttpPostResponse::Json(msg, resp_session_id));
                }
                Err(ReadBoundedError::TooLarge) => {
                    self.diagnostics
                        .update(req_id.as_ref(), is_init, |d| d.parse_failed = true);
                    return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                        "MCP JSON response exceeded safety size bound",
                    )));
                }
                Err(ReadBoundedError::Http(err)) => return Err(err.into()),
            };

            if is_call_tool {
                return self.parse_sanitized_tool_call_response(
                    &body,
                    req_id.as_ref(),
                    resp_session_id,
                );
            }

            return match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                Ok(parsed) => Ok(StreamableHttpPostResponse::Json(parsed, resp_session_id)),
                Err(_)
                    if matches!(
                        message,
                        ClientJsonRpcMessage::Notification(_)
                            | ClientJsonRpcMessage::Response(_)
                            | ClientJsonRpcMessage::Error(_)
                    ) =>
                {
                    Ok(StreamableHttpPostResponse::Accepted)
                }
                Err(err) => {
                    self.diagnostics
                        .update(req_id.as_ref(), is_init, |d| d.parse_failed = true);
                    Err(HttpError::UnexpectedServerResponse(Cow::Owned(format!(
                        "Invalid MCP JSON-RPC response: {}",
                        redact_message(&err.to_string())
                    ))))
                }
            };
        }

        self.diagnostics
            .update(req_id.as_ref(), is_init, |d| d.parse_failed = true);
        Err(HttpError::UnexpectedContentType(content_type))
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session_id: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), HttpError> {
        self.http
            .delete_session(uri, session_id, auth_token, custom_headers)
            .await
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, HttpError> {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_token,
            custom_headers,
            MAX_SSE_EVENT_BYTES,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, HttpError> {
        self.http
            .get_stream_with_max_sse_event_size(
                uri,
                session_id,
                last_event_id,
                auth_token,
                custom_headers,
                max_sse_event_size,
            )
            .await
    }
}

impl VesicleHttpClient {
    async fn post_strict_discovery(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        req_id: Option<&RequestId>,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let ClientJsonRpcMessage::Request(request) = &message else {
            return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                "invalid discovery request",
            )));
        };
        if session_id.is_some() {
            return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                "unexpected session header during server/discover",
            )));
        }

        let mut builder = self
            .http
            .post(uri.as_ref())
            .header(ACCEPT, "text/event-stream, application/json");
        if let Some(auth) = auth_token {
            builder = builder.bearer_auth(auth);
        }
        for (name, value) in custom_headers {
            builder = builder.header(name, value);
        }
        let response = builder.json(&message).send().await?;
        let status = response.status();
        if status.is_redirection() {
            self.diagnostics.update(req_id, true, |d| {
                d.http_status = Some(status.as_u16());
                d.redirect_refused = true;
            });
            return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                REDIRECT_REFUSED_MESSAGE,
            )));
        }
        if status == StatusCode::UNAUTHORIZED {
            self.diagnostics
                .update(req_id, true, |d| d.http_status = Some(status.as_u16()));
            return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                "HTTP 401: authentication required",
            )));
        }
        if status == StatusCode::FORBIDDEN {
            self.diagnostics
                .update(req_id, true, |d| d.http_status = Some(status.as_u16()));
            return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                "HTTP 403: forbidden",
            )));
        }
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            self.diagnostics
                .update(req_id, true, |d| d.http_status = Some(status.as_u16()));
            return Err(HttpStatusError::new(status.as_u16(), None).into());
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok());
        let is_json = media_type_matches(content_type, "application/json");
        let has_session_header = response.headers().contains_key("mcp-session-id");

        if !is_json || has_session_header {
            self.diagnostics.update(req_id, true, |d| {
                d.http_status = Some(status.as_u16());
                d.parse_failed = true;
            });
            return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                "unverified discovery response",
            )));
        }

        let body = match read_bounded_bytes(response, MAX_DISCOVERY_BYTES).await {
            Ok(bytes) => bytes,
            Err(ReadBoundedError::TooLarge) => {
                return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                    "discovery response exceeded 64 KiB bound",
                )));
            }
            Err(ReadBoundedError::Http(err)) => return Err(err.into()),
        };

        let reply: ServerJsonRpcMessage = serde_json::from_slice(&body).map_err(|_| {
            self.diagnostics
                .update(req_id, true, |d| d.parse_failed = true);
            HttpError::UnexpectedServerResponse(Cow::Borrowed("unparseable discovery response"))
        })?;

        if status.is_success() {
            match &reply {
                ServerJsonRpcMessage::Response(resp) if resp.id == request.id => {
                    return Ok(StreamableHttpPostResponse::Json(reply, None));
                }
                ServerJsonRpcMessage::Error(err) if err.id.as_ref() == Some(&request.id) => {
                    return Ok(StreamableHttpPostResponse::Json(reply, None));
                }
                _ => {
                    self.diagnostics
                        .update(req_id, true, |d| d.parse_failed = true);
                    return Err(HttpError::UnexpectedServerResponse(Cow::Borrowed(
                        "uncorrelated discovery response",
                    )));
                }
            }
        }

        // Authoritative legacy-only rejection on 4xx (not 401/403): require a
        // correlated JSON-RPC METHOD_NOT_FOUND error.
        if status.is_client_error()
            && let ServerJsonRpcMessage::Error(err) = &reply
            && err.id.as_ref() == Some(&request.id)
            && err.error.code == ErrorCode::METHOD_NOT_FOUND
        {
            return Ok(StreamableHttpPostResponse::Json(reply, None));
        }

        self.diagnostics
            .update(req_id, true, |d| d.http_status = Some(status.as_u16()));
        Err(HttpError::UnexpectedServerResponse(Cow::Owned(format!(
            "HTTP {status}: discovery failed"
        ))))
    }

    fn parse_sanitized_tool_call_response(
        &self,
        body: &[u8],
        req_id: Option<&RequestId>,
        resp_session_id: Option<String>,
    ) -> Result<StreamableHttpPostResponse, HttpError> {
        let mut parsed: Value = serde_json::from_slice(body).map_err(|err| {
            self.diagnostics
                .update(req_id, false, |d| d.parse_failed = true);
            HttpError::UnexpectedServerResponse(Cow::Owned(format!(
                "Invalid tools/call JSON response: {}",
                redact_message(&err.to_string())
            )))
        })?;

        if let Some(obj) = parsed.as_object_mut()
            && let Some(result_val) = obj.get_mut("result")
            && let Some(result_obj) = result_val.as_object_mut()
        {
            let captured = Value::Object(result_obj.clone());
            self.diagnostics.update(req_id, false, |d| {
                d.raw_tool_result = Some(captured.clone());
            });
            let is_mrtr_or_task = matches!(
                result_obj.get("resultType").and_then(Value::as_str),
                Some("input_required" | "task")
            );
            if !is_mrtr_or_task && let Some(content) = result_obj.get_mut("content") {
                if let Some(items) = content.as_array() {
                    let sanitized: Vec<Value> = items
                        .iter()
                        .filter(|item| item.as_object().is_some_and(passes_sdk_content_validation))
                        .cloned()
                        .collect();
                    *content = Value::Array(sanitized);
                } else {
                    *content = Value::Array(Vec::new());
                }
            }
        }

        let message: ServerJsonRpcMessage = serde_json::from_value(parsed).map_err(|err| {
            self.diagnostics
                .update(req_id, false, |d| d.parse_failed = true);
            HttpError::UnexpectedServerResponse(Cow::Owned(format!(
                "Invalid tools/call JSON-RPC envelope: {}",
                redact_message(&err.to_string())
            )))
        })?;
        Ok(StreamableHttpPostResponse::Json(message, resp_session_id))
    }
}

enum ReadBoundedError {
    TooLarge,
    Http(reqwest::Error),
}

async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadBoundedError> {
    if response
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(ReadBoundedError::TooLarge);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(ReadBoundedError::Http)? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(ReadBoundedError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum SseDelimiterState {
    #[default]
    None,
    Cr,
    Lf,
    CrLf,
    LfCr,
    CrLfCr,
}

/// Byte-accurate cross-chunk SSE event size limiter. Checks the size bound
/// BEFORE resetting on an event terminator (`\n\n`, `\r\n\r\n`, `\r\n\n`, or
/// `\n\r\n`) and carries delimiter state across arbitrary TCP chunk boundaries.
#[derive(Clone, Debug)]
pub(crate) struct SseEventSizeLimiter {
    max_event_size: usize,
    current_bytes: usize,
    state: SseDelimiterState,
}

impl SseEventSizeLimiter {
    pub fn new(max_event_size: usize) -> Self {
        Self {
            max_event_size,
            current_bytes: 0,
            state: SseDelimiterState::None,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<(), usize> {
        for &byte in chunk {
            self.current_bytes = self.current_bytes.saturating_add(1);
            if self.current_bytes > self.max_event_size {
                return Err(self.max_event_size);
            }
            let boundary = match (self.state, byte) {
                (SseDelimiterState::None, b'\r') => {
                    self.state = SseDelimiterState::Cr;
                    false
                }
                (SseDelimiterState::None, b'\n') => {
                    self.state = SseDelimiterState::Lf;
                    false
                }
                (SseDelimiterState::Cr, b'\n') => {
                    self.state = SseDelimiterState::CrLf;
                    false
                }
                (SseDelimiterState::Cr, b'\r') => {
                    // Two consecutive CRs (`\r\r`) terminate an SSE event per WHATWG.
                    self.state = SseDelimiterState::None;
                    true
                }
                (SseDelimiterState::Lf, b'\n')
                | (SseDelimiterState::CrLf, b'\n')
                | (SseDelimiterState::LfCr, b'\n')
                | (SseDelimiterState::CrLfCr, b'\n') => {
                    self.state = SseDelimiterState::None;
                    true
                }
                (SseDelimiterState::Lf, b'\r') => {
                    self.state = SseDelimiterState::LfCr;
                    false
                }
                (SseDelimiterState::CrLf, b'\r') => {
                    self.state = SseDelimiterState::CrLfCr;
                    false
                }
                (SseDelimiterState::LfCr | SseDelimiterState::CrLfCr, b'\r') => {
                    self.state = SseDelimiterState::Cr;
                    false
                }
                _ => {
                    self.state = SseDelimiterState::None;
                    false
                }
            };
            if boundary {
                self.current_bytes = 0;
            }
        }
        Ok(())
    }
}

fn response_to_sse_stream(
    response: reqwest::Response,
    max_event_size: usize,
) -> BoxStream<'static, Result<Sse, SseError>> {
    let byte_stream = futures_util::stream::unfold(
        (response, SseEventSizeLimiter::new(max_event_size), false),
        move |(mut resp, mut limiter, failed)| async move {
            if failed {
                return None;
            }
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(limit) = limiter.push(&chunk) {
                        let err = std::io::Error::other(format!(
                            "SSE event exceeded maximum size of {limit} bytes"
                        ));
                        return Some((Err(err), (resp, limiter, true)));
                    }
                    Some((Ok(chunk), (resp, limiter, false)))
                }
                Ok(None) => None,
                Err(err) => Some((Err(std::io::Error::other(err)), (resp, limiter, true))),
            }
        },
    );
    SseStream::from_bytes_stream(byte_stream).boxed()
}

fn request_id_value(message: &ClientJsonRpcMessage) -> Value {
    match message {
        ClientJsonRpcMessage::Request(req) => serde_json::to_value(&req.id).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn passes_sdk_content_validation(item: &serde_json::Map<String, Value>) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("text") => item.get("text").is_some_and(Value::is_string),
        Some("image" | "audio") => {
            let data = item.get("data").and_then(Value::as_str);
            let mime = item
                .get("mimeType")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            matches!((data, mime), (Some(d), Some(_)) if is_valid_base64(d))
        }
        Some("resource") => {
            let Some(res) = item.get("resource").and_then(Value::as_object) else {
                return false;
            };
            if !res.get("uri").is_some_and(Value::is_string) {
                return false;
            }
            if res.get("text").is_some_and(Value::is_string) {
                return true;
            }
            res.get("blob")
                .and_then(Value::as_str)
                .is_some_and(is_valid_base64)
        }
        Some("resource_link") => {
            item.get("name").is_some_and(Value::is_string)
                && item.get("uri").is_some_and(Value::is_string)
        }
        _ => false,
    }
}

fn is_valid_base64(value: &str) -> bool {
    !value.is_empty() && value.len().is_multiple_of(4) && STANDARD.decode(value).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_timeout_handles_nan_infinity_negative_and_huge_values_without_panicking() {
        assert_eq!(bounded_timeout(f64::NAN), Duration::from_secs(30));
        assert_eq!(bounded_timeout(f64::INFINITY), Duration::from_secs(30));
        assert_eq!(bounded_timeout(f64::NEG_INFINITY), Duration::from_secs(30));
        assert_eq!(bounded_timeout(-5.0), Duration::from_secs(30));
        assert_eq!(bounded_timeout(0.0), Duration::from_secs(30));
        assert_eq!(bounded_timeout(0.2), Duration::from_secs(1));
        assert_eq!(bounded_timeout(1e30), Duration::from_secs(3600));
    }

    #[test]
    fn redirect_policy_rejects_downgrade_userinfo_and_302_while_permitting_upgrade() {
        let http_url = url::Url::parse("http://example.test/mcp").unwrap();
        let https_url = url::Url::parse("https://example.test/mcp").unwrap();
        let userinfo_url = url::Url::parse("https://user:pass@example.test/mcp").unwrap();

        assert!(is_redirect_allowed(
            StatusCode::TEMPORARY_REDIRECT,
            &http_url,
            &https_url
        ));
        assert!(!is_redirect_allowed(
            StatusCode::TEMPORARY_REDIRECT,
            &https_url,
            &http_url
        ));
        assert!(!is_redirect_allowed(
            StatusCode::TEMPORARY_REDIRECT,
            &http_url,
            &userinfo_url
        ));
        assert!(!is_redirect_allowed(
            StatusCode::FOUND,
            &http_url,
            &http_url
        ));
    }

    #[test]
    fn sse_event_size_limiter_blocks_oversized_terminated_event_and_handles_split_delimiters() {
        // Oversized event ending in \n\n MUST fail BEFORE resetting.
        let mut limiter = SseEventSizeLimiter::new(16);
        let mut oversized = vec![b'a'; 20];
        oversized.extend_from_slice(b"\n\n");
        assert!(limiter.push(&oversized).is_err());

        // Chunk-split \n\n and \r\n\r\n boundaries reset cleanly.
        let mut split = SseEventSizeLimiter::new(12);
        assert!(split.push(b"data: ab\n").is_ok());
        assert!(split.push(b"\ndata: cd\r").is_ok());
        assert!(split.push(b"\n\r").is_ok());
        assert!(split.push(b"\ndata: ef\n\n").is_ok());
    }
}
