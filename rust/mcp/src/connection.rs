use std::{borrow::Cow, collections::HashSet, sync::Arc, time::Duration};

use rmcp::{
    ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient, ServiceError,
    model::{
        CallToolRequest, CallToolRequestParams, ClientCapabilities, ClientConfig, CustomRequest,
        CustomResult, ElicitRequestParams, ElicitResult, ErrorCode, ErrorData, Implementation,
        ListToolsRequest, PaginatedRequestParams, ProtocolVersion, RequestId, ServerResult,
    },
    service::{ClientInitializeError, PeerRequestOptions, RequestContext, RunningService},
    transport::{
        StreamableHttpClientTransport, common::client_side_sse::NeverRetry,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use crate::{
    transport::{
        MAX_SSE_EVENT_BYTES, REDIRECT_REFUSED_MESSAGE, RequestDiag, TransportDiagnostics,
        VesicleHttpClient, bounded_timeout,
    },
    types::{
        McpCancellation, McpError, McpFailureKind, McpNegotiationMode, McpProtocolEra, McpRawTool,
        McpServerConfig, McpToolCallResult, normalize_tool_call_result, redact_message,
    },
};

const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_TOOL_LIST_PAGES: usize = 256;

#[derive(Clone, Debug, PartialEq)]
pub struct McpConnectionInfo {
    pub server_id: String,
    pub generation: u64,
    pub negotiation: McpNegotiationMode,
    pub era: McpProtocolEra,
    pub protocol_version: String,
    pub capabilities: Option<Value>,
    pub server_info: Option<Value>,
}

/// Tools-only MCP client handler that explicitly rejects all server-initiated
/// callback capabilities (sampling, roots, elicitation, custom requests).
#[derive(Clone)]
struct VesicleClientHandler {
    config: ClientConfig,
}

impl VesicleClientHandler {
    fn new(protocol_version: &str) -> Self {
        let version = parse_protocol_version(protocol_version);
        let config = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("Prism Vesicle", env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(version);
        Self { config }
    }
}

#[expect(deprecated)]
impl ClientHandler for VesicleClientHandler {
    fn get_info(&self) -> ClientConfig {
        self.config.clone()
    }

    fn create_message(
        &self,
        _params: rmcp::model::CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::CreateMessageResult, ErrorData>> + Send + '_
    {
        std::future::ready(Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "sampling is not supported",
            None,
        )))
    }

    fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<rmcp::model::ListRootsResult, ErrorData>> + Send + '_
    {
        std::future::ready(Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "roots are not supported",
            None,
        )))
    }

    fn create_elicitation(
        &self,
        _request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<ElicitResult, ErrorData>> + Send + '_ {
        std::future::ready(Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "elicitation is not supported",
            None,
        )))
    }

    fn on_custom_request(
        &self,
        _request: CustomRequest,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<CustomResult, ErrorData>> + Send + '_ {
        std::future::ready(Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            "server-initiated custom requests are not supported",
            None,
        )))
    }
}

/// Ensures per-request diagnostic entries are always cleaned up even if the
/// owning future is dropped mid-flight.
struct RequestDiagGuard {
    diagnostics: TransportDiagnostics,
    id: Option<RequestId>,
}

impl RequestDiagGuard {
    fn new(diagnostics: TransportDiagnostics, id: RequestId) -> Self {
        Self {
            diagnostics,
            id: Some(id),
        }
    }

    fn take(mut self) -> RequestDiag {
        self.id
            .take()
            .map(|id| self.diagnostics.take_request_diag(&id))
            .unwrap_or_default()
    }
}

impl Drop for RequestDiagGuard {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.diagnostics.remove_request_diag(&id);
        }
    }
}

struct ActiveConnection {
    service: Option<RunningService<RoleClient, VesicleClientHandler>>,
    diagnostics: TransportDiagnostics,
    info: McpConnectionInfo,
    reconnecting: bool,
    closed: bool,
}

pub struct McpConnection {
    config: McpServerConfig,
    state: Mutex<ActiveConnection>,
}

impl McpConnection {
    pub async fn connect(
        config: McpServerConfig,
        cancel: Option<&McpCancellation>,
    ) -> Result<Self, McpError> {
        if cancel.is_some_and(McpCancellation::is_cancelled) {
            return Err(McpError::cancelled());
        }
        let active = establish_connection(&config, 1, cancel).await?;
        Ok(Self {
            config,
            state: Mutex::new(active),
        })
    }

    pub async fn info(&self) -> McpConnectionInfo {
        self.state.lock().await.info.clone()
    }

    pub async fn list_tools(
        &self,
        cancel: Option<&McpCancellation>,
    ) -> Result<Vec<McpRawTool>, McpError> {
        if cancel.is_some_and(McpCancellation::is_cancelled) {
            return Err(McpError::cancelled());
        }
        let first_attempt = self.list_tools_once(cancel).await;
        match first_attempt {
            Ok(tools) => Ok(tools),
            Err(error) if error.cancelled => Err(error),
            Err(error) if should_reconnect_after_list_error(&error) => {
                if self.reconnect(cancel).await {
                    self.list_tools_once(cancel).await
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        cancel: Option<&McpCancellation>,
    ) -> Result<McpToolCallResult, McpError> {
        if cancel.is_some_and(McpCancellation::is_cancelled) {
            return Err(McpError::cancelled());
        }
        let timeout = bounded_timeout(self.config.timeout_seconds);

        let (pending, diag_guard) = {
            let guard = self.state.lock().await;
            let Some(service) = guard.service.as_ref() else {
                return Err(McpError::classified(
                    McpFailureKind::Transport,
                    format!("MCP server {} is disconnected.", self.config.id),
                ));
            };
            let params = CallToolRequestParams::new(name.to_owned()).with_arguments(arguments);
            let mut options = PeerRequestOptions::default();
            options.timeout = Some(timeout);
            let handle = service
                .send_cancellable_request(CallToolRequest::new(params).into(), options)
                .await
                .map_err(|err| classify_service_error(err, &RequestDiag::default()))?;
            let diag_guard = RequestDiagGuard::new(guard.diagnostics.clone(), handle.id.clone());
            (handle, diag_guard)
        };

        let response = await_cancellable(pending, timeout, cancel).await;
        let diag = diag_guard.take();

        match response {
            Ok(ServerResult::CallToolResult(result)) => {
                let raw = match diag.raw_tool_result {
                    Some(raw) => raw,
                    None => serde_json::to_value(&result).map_err(|_| {
                        McpError::classified(
                            McpFailureKind::Protocol,
                            format!(
                                "MCP server {} returned an unserializable tools/call result.",
                                self.config.id
                            ),
                        )
                    })?,
                };
                Ok(normalize_tool_call_result(&raw))
            }
            Ok(ServerResult::InputRequiredResult(_)) => {
                // Fail-closed rejection of modern MRTR `input_required`: never
                // auto-fulfill or report success.
                Ok(normalize_tool_call_result(
                    &serde_json::json!({ "resultType": "input_required" }),
                ))
            }
            Ok(ServerResult::CreateTaskResult(_)) => {
                // Fail-closed rejection of SEP-2663 tasks.
                Ok(normalize_tool_call_result(
                    &serde_json::json!({ "resultType": "task" }),
                ))
            }
            Ok(_) => Err(McpError::classified(
                McpFailureKind::Protocol,
                format!(
                    "MCP server {} returned no processable tools/call result.",
                    self.config.id
                ),
            )),
            Err(AwaitFailure::Cancelled) => Err(McpError::cancelled()),
            Err(AwaitFailure::Timeout) => Err(McpError::classified(
                McpFailureKind::Timeout,
                "MCP request timed out.",
            )),
            Err(AwaitFailure::Service(service_err)) => {
                let classified = classify_service_error(service_err, &diag);
                if classified.failure_kind == Some(McpFailureKind::Routing) {
                    return Err(classified);
                }
                if classified.failure_kind == Some(McpFailureKind::Auth) {
                    return Err(classified);
                }
                // SDK strict deserialization may reject content Vesicle accepts;
                // fall back to the raw payload captured by the transport wrapper.
                if diag.parse_failed
                    && let Some(raw) = diag.raw_tool_result
                {
                    return Ok(normalize_tool_call_result(&raw));
                }
                if is_connection_level_error(&classified, &diag) {
                    // Never replay tools/call after a connection-level failure;
                    // best-effort reconnect for subsequent turns only.
                    let _ = self.reconnect(None).await;
                    return Err(McpError::classified(
                        McpFailureKind::Transport,
                        format!(
                            "MCP server {} connection error: tools/call was not replayed.",
                            self.config.id
                        ),
                    ));
                }
                Err(classified)
            }
        }
    }

    pub async fn close(&self) -> Result<(), McpError> {
        let service = {
            let mut guard = self.state.lock().await;
            guard.closed = true;
            guard.service.take()
        };
        if let Some(service) = service {
            close_service(service).await;
        }
        Ok(())
    }

    async fn list_tools_once(
        &self,
        cancel: Option<&McpCancellation>,
    ) -> Result<Vec<McpRawTool>, McpError> {
        let timeout = bounded_timeout(self.config.timeout_seconds);
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();

        for _ in 0..MAX_TOOL_LIST_PAGES {
            if cancel.is_some_and(McpCancellation::is_cancelled) {
                return Err(McpError::cancelled());
            }
            let (pending, diag_guard) = {
                let guard = self.state.lock().await;
                let Some(service) = guard.service.as_ref() else {
                    return Err(McpError::classified(
                        McpFailureKind::Transport,
                        format!("MCP server {} is disconnected.", self.config.id),
                    ));
                };
                let request = cursor
                    .as_ref()
                    .map(|c| {
                        ListToolsRequest::with_param(
                            PaginatedRequestParams::default().with_cursor(Some(c.clone())),
                        )
                    })
                    .unwrap_or_default();
                let mut options = PeerRequestOptions::default();
                options.timeout = Some(timeout);
                let handle = service
                    .send_cancellable_request(request.into(), options)
                    .await
                    .map_err(|err| classify_service_error(err, &RequestDiag::default()))?;
                let diag_guard =
                    RequestDiagGuard::new(guard.diagnostics.clone(), handle.id.clone());
                (handle, diag_guard)
            };

            let response = await_cancellable(pending, timeout, cancel).await;
            let diag = diag_guard.take();
            let result = match response {
                Ok(ServerResult::ListToolsResult(list)) => list,
                Ok(_) => {
                    return Err(McpError::classified(
                        McpFailureKind::Protocol,
                        format!(
                            "MCP server {} returned unexpected tools/list response.",
                            self.config.id
                        ),
                    ));
                }
                Err(AwaitFailure::Cancelled) => return Err(McpError::cancelled()),
                Err(AwaitFailure::Timeout) => {
                    return Err(McpError::classified(
                        McpFailureKind::Timeout,
                        "MCP request timed out.",
                    ));
                }
                Err(AwaitFailure::Service(service_err)) => {
                    return Err(classify_service_error(service_err, &diag));
                }
            };

            for tool in result.tools {
                let schema = tool.schema_as_json_value();
                tools.push(McpRawTool {
                    name: tool.name.into_owned(),
                    description: tool.description.map(Cow::into_owned),
                    input_schema: Some(schema),
                    input_schema_snake: None,
                });
            }

            let next = result
                .next_cursor
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            match next {
                Some(next_cursor) => {
                    if !seen_cursors.insert(next_cursor.clone()) {
                        return Err(McpError::classified(
                            McpFailureKind::Protocol,
                            format!(
                                "MCP server {} returned a cyclic tools/list cursor.",
                                self.config.id
                            ),
                        ));
                    }
                    cursor = Some(next_cursor);
                }
                None => return Ok(tools),
            }
        }

        Err(McpError::classified(
            McpFailureKind::Protocol,
            format!(
                "MCP server {} exceeded maximum tools/list pagination depth ({MAX_TOOL_LIST_PAGES}).",
                self.config.id
            ),
        ))
    }

    async fn reconnect(&self, cancel: Option<&McpCancellation>) -> bool {
        let (old_service, next_gen) = {
            let mut guard = self.state.lock().await;
            if guard.closed || guard.reconnecting {
                return false;
            }
            guard.reconnecting = true;
            (guard.service.take(), guard.info.generation + 1)
        };
        if let Some(old) = old_service {
            close_service(old).await;
        }
        let established = establish_connection(&self.config, next_gen, cancel).await;
        let orphan_to_close = {
            let mut guard = self.state.lock().await;
            guard.reconnecting = false;
            match established {
                Ok(mut active) => {
                    if guard.closed {
                        active.service.take()
                    } else {
                        *guard = active;
                        return true;
                    }
                }
                Err(_) => return false,
            }
        };
        if let Some(orphan) = orphan_to_close {
            close_service(orphan).await;
        }
        false
    }
}

async fn establish_connection(
    config: &McpServerConfig,
    generation: u64,
    cancel: Option<&McpCancellation>,
) -> Result<ActiveConnection, McpError> {
    match config.negotiation {
        McpNegotiationMode::Legacy => {
            open_single_era(config, McpProtocolEra::Legacy, false, generation, cancel).await
        }
        McpNegotiationMode::Modern => {
            open_single_era(config, McpProtocolEra::Modern, false, generation, cancel).await
        }
        McpNegotiationMode::Auto => {
            match open_single_era(config, McpProtocolEra::Modern, true, generation, cancel).await {
                Ok(active) => Ok(active),
                Err(error) if error.cancelled => Err(error),
                Err(error) if error.failure_kind == Some(McpFailureKind::Probe) => {
                    // Authoritative legacy-only signal from `server/discover`:
                    // open a fresh legacy `initialize` connection.
                    open_single_era(config, McpProtocolEra::Legacy, false, generation, cancel).await
                }
                Err(error) => Err(error),
            }
        }
    }
}

async fn open_single_era(
    config: &McpServerConfig,
    era: McpProtocolEra,
    check_discovery: bool,
    generation: u64,
    cancel: Option<&McpCancellation>,
) -> Result<ActiveConnection, McpError> {
    if cancel.is_some_and(McpCancellation::is_cancelled) {
        return Err(McpError::cancelled());
    }

    let diagnostics = TransportDiagnostics::default();
    let http_client = VesicleHttpClient::build(config, check_discovery, diagnostics.clone())?;
    let mut transport_cfg = StreamableHttpClientTransportConfig::with_uri(config.url.clone())
        .max_sse_event_size(MAX_SSE_EVENT_BYTES)
        .reinit_on_expired_session(false);
    transport_cfg.retry_config = Arc::new(NeverRetry::default());
    let transport = StreamableHttpClientTransport::with_client(http_client, transport_cfg);

    let lifecycle = match era {
        McpProtocolEra::Legacy | McpProtocolEra::Unknown => ClientLifecycleMode::Initialize,
        McpProtocolEra::Modern => {
            let versions: Vec<ProtocolVersion> = config
                .supported_protocol_versions
                .iter()
                .map(|v| parse_protocol_version(v))
                .collect();
            if versions.is_empty() {
                return Err(McpError::classified(
                    McpFailureKind::Config,
                    format!(
                        "MCP server \"{}\" has no supported modern protocol version.",
                        config.id
                    ),
                ));
            }
            ClientLifecycleMode::Discover {
                preferred_versions: versions,
            }
        }
    };

    let handler = VesicleClientHandler::new(&config.protocol_version);
    let timeout = bounded_timeout(config.timeout_seconds);
    let serve_fut = handler.serve_with_lifecycle(transport, lifecycle);

    let result = match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err(McpError::cancelled()),
                res = tokio::time::timeout(timeout, serve_fut) => res,
            }
        }
        None => tokio::time::timeout(timeout, serve_fut).await,
    };

    let service = match result {
        Ok(Ok(service)) => service,
        Ok(Err(err)) => {
            let init_diag = diagnostics.take_init_diag();
            return Err(classify_init_error(err, check_discovery, &init_diag));
        }
        Err(_) => {
            return Err(McpError::classified(
                McpFailureKind::Timeout,
                format!("MCP server \"{}\" connection timed out.", config.id),
            ));
        }
    };

    // Discard startup diagnostics now that handshake/discovery succeeded.
    diagnostics.reset_init();

    let peer_info = service.peer_info();
    let protocol_version = peer_info
        .as_ref()
        .map(|info| info.protocol_version.to_string())
        .unwrap_or_else(|| config.protocol_version.clone());
    let capabilities = peer_info
        .as_ref()
        .and_then(|info| serde_json::to_value(&info.capabilities).ok());
    let server_info = peer_info
        .as_ref()
        .and_then(|info| info.server_info.as_ref())
        .and_then(|info| serde_json::to_value(info).ok());

    let info = McpConnectionInfo {
        server_id: config.id.clone(),
        generation,
        negotiation: config.negotiation,
        era,
        protocol_version,
        capabilities,
        server_info,
    };

    Ok(ActiveConnection {
        service: Some(service),
        diagnostics,
        info,
        reconnecting: false,
        closed: false,
    })
}

enum AwaitFailure {
    Cancelled,
    Timeout,
    Service(ServiceError),
}

async fn await_cancellable(
    mut handle: rmcp::service::RequestHandle<RoleClient>,
    timeout: Duration,
    cancel: Option<&McpCancellation>,
) -> Result<ServerResult, AwaitFailure> {
    match cancel {
        Some(token) => {
            let wait_cancel = token.cancelled();
            let sleep = tokio::time::sleep(timeout);
            tokio::pin!(wait_cancel);
            tokio::pin!(sleep);
            let outcome = tokio::select! {
                biased;
                _ = &mut wait_cancel => Err(true),
                _ = &mut sleep => Err(false),
                res = &mut handle.rx => Ok(res),
            };
            match outcome {
                Ok(Ok(Ok(server_result))) => Ok(server_result),
                Ok(Ok(Err(service_err))) => Err(AwaitFailure::Service(service_err)),
                Ok(Err(_)) => Err(AwaitFailure::Service(ServiceError::TransportClosed)),
                Err(true) => {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(2),
                        handle.cancel(Some("cancelled".to_owned())),
                    )
                    .await;
                    Err(AwaitFailure::Cancelled)
                }
                Err(false) => {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(1),
                        handle.cancel(Some("timeout".to_owned())),
                    )
                    .await;
                    Err(AwaitFailure::Timeout)
                }
            }
        }
        None => match handle.await_response().await {
            Ok(result) => Ok(result),
            Err(ServiceError::Timeout { .. }) => Err(AwaitFailure::Timeout),
            Err(ServiceError::Cancelled { .. }) => Err(AwaitFailure::Cancelled),
            Err(service_err) => Err(AwaitFailure::Service(service_err)),
        },
    }
}

fn classify_init_error(
    error: ClientInitializeError,
    check_discovery: bool,
    diag: &RequestDiag,
) -> McpError {
    if diag.redirect_refused {
        return McpError::classified(McpFailureKind::Routing, REDIRECT_REFUSED_MESSAGE);
    }
    if matches!(diag.http_status, Some(401 | 403)) {
        return McpError::classified(McpFailureKind::Auth, redact_message(&error.to_string()));
    }
    match error {
        ClientInitializeError::JsonRpcError(err)
            if check_discovery && err.code == ErrorCode::METHOD_NOT_FOUND =>
        {
            // Sentinel failure kind signaling `establish_connection` to open a
            // fresh legacy `initialize` connection during `auto` negotiation.
            McpError::classified(McpFailureKind::Probe, "server/discover unsupported")
        }
        ClientInitializeError::NoCompatibleProtocolVersion { .. } => McpError::classified(
            McpFailureKind::ModernNegotiation,
            redact_message(&error.to_string()),
        ),
        ClientInitializeError::Cancelled => McpError::cancelled(),
        ClientInitializeError::JsonRpcError(err) => {
            McpError::classified(McpFailureKind::Protocol, redact_message(&err.message))
        }
        ClientInitializeError::TransportError { error, .. } => {
            if diag.parse_failed {
                return McpError::classified(
                    McpFailureKind::Protocol,
                    redact_message(&error.to_string()),
                );
            }
            let text = error.to_string();
            let lower = text.to_ascii_lowercase();
            let kind = if lower.contains("timed out") || lower.contains("timeout") {
                McpFailureKind::Timeout
            } else if lower.contains("401") || lower.contains("403") || lower.contains("auth") {
                McpFailureKind::Auth
            } else {
                McpFailureKind::Transport
            };
            McpError::classified(kind, redact_message(&text))
        }
        other => McpError::classified(McpFailureKind::Protocol, redact_message(&other.to_string())),
    }
}

fn classify_service_error(error: ServiceError, diag: &RequestDiag) -> McpError {
    if diag.redirect_refused {
        return McpError::classified(McpFailureKind::Routing, REDIRECT_REFUSED_MESSAGE);
    }
    if matches!(diag.http_status, Some(401 | 403)) {
        return McpError::classified(McpFailureKind::Auth, redact_message(&error.to_string()));
    }
    match error {
        ServiceError::McpError(err) => {
            McpError::classified(McpFailureKind::Protocol, redact_message(&err.message))
        }
        ServiceError::Timeout { .. } => {
            McpError::classified(McpFailureKind::Timeout, "MCP request timed out.")
        }
        ServiceError::Cancelled { .. } => McpError::cancelled(),
        ServiceError::TransportClosed => {
            McpError::classified(McpFailureKind::Transport, "MCP transport closed.")
        }
        ServiceError::TransportSend(err) => {
            if diag.parse_failed {
                return McpError::classified(
                    McpFailureKind::Protocol,
                    redact_message(&err.to_string()),
                );
            }
            let text = err.to_string();
            let lower = text.to_ascii_lowercase();
            if lower.contains("redirect") {
                return McpError::classified(McpFailureKind::Routing, REDIRECT_REFUSED_MESSAGE);
            }
            if lower.contains("401")
                || lower.contains("403")
                || lower.contains("auth required")
                || lower.contains("insufficient scope")
            {
                return McpError::classified(McpFailureKind::Auth, redact_message(&text));
            }
            if diag.http_status == Some(404) || lower.contains("session expired") {
                return McpError::classified(McpFailureKind::StaleSession, redact_message(&text));
            }
            if lower.contains("timed out") || lower.contains("timeout") {
                return McpError::classified(McpFailureKind::Timeout, redact_message(&text));
            }
            if lower.contains("unexpected content type")
                || lower.contains("invalid mcp json")
                || lower.contains("invalid tools/call json")
            {
                return McpError::classified(McpFailureKind::Protocol, redact_message(&text));
            }
            McpError::classified(McpFailureKind::Transport, redact_message(&text))
        }
        other => McpError::classified(McpFailureKind::Protocol, redact_message(&other.to_string())),
    }
}

fn should_reconnect_after_list_error(error: &McpError) -> bool {
    matches!(
        error.failure_kind,
        Some(McpFailureKind::Transport | McpFailureKind::Timeout | McpFailureKind::StaleSession)
    )
}

fn is_connection_level_error(error: &McpError, diag: &RequestDiag) -> bool {
    if diag.redirect_refused || diag.parse_failed || matches!(diag.http_status, Some(401 | 403)) {
        return false;
    }
    if matches!(diag.http_status, Some(404 | 408 | 502 | 503 | 504)) {
        return true;
    }
    matches!(
        error.failure_kind,
        Some(McpFailureKind::Transport | McpFailureKind::StaleSession)
    )
}

fn parse_protocol_version(raw: &str) -> ProtocolVersion {
    match raw.trim() {
        "2026-07-28" => ProtocolVersion::V_2026_07_28,
        "2025-11-25" => ProtocolVersion::V_2025_11_25,
        "2025-06-18" => ProtocolVersion::V_2025_06_18,
        "2025-03-26" => ProtocolVersion::V_2025_03_26,
        "2024-11-05" => ProtocolVersion::V_2024_11_05,
        other => serde_json::from_value(Value::String(other.to_owned()))
            .unwrap_or(ProtocolVersion::V_2025_03_26),
    }
}

async fn close_service(service: RunningService<RoleClient, VesicleClientHandler>) {
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, service.cancel()).await;
}
