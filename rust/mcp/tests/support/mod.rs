#![allow(dead_code)]

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MockEra {
    Legacy,
    Modern,
}

#[derive(Clone, Debug)]
pub struct WireObservation {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub json_rpc_id: Option<Value>,
    pub has_meta_envelope: bool,
    pub tool_name: Option<String>,
    pub cancelled_request_id: Option<Value>,
}

pub type ToolHandler = Arc<dyn Fn(&str, &Value) -> MockToolOutcome + Send + Sync>;

#[derive(Clone)]
pub enum MockBehavior {
    Normal {
        tools: Vec<Value>,
        page_size: Option<usize>,
        tool_handler: ToolHandler,
    },
    HttpStatus {
        status: u16,
        body: String,
        headers: Vec<(String, String)>,
    },
    Redirect {
        status: u16,
        location: String,
        /// When set, requests to this path are forwarded to the inner normal handler.
        target_path: Option<String>,
        tools: Vec<Value>,
    },
    /// Custom per-request responder for fault-injection & negative discovery tests.
    Custom(Arc<dyn Fn(&Value) -> CustomResponse + Send + Sync>),
}

#[derive(Clone)]
pub enum CustomResponse {
    Http {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Hold the connection open until timeout/drop.
    Hang,
}

#[derive(Clone)]
pub enum MockToolOutcome {
    JsonResult(Value),
    DelayedJsonResult {
        delay: Duration,
        result: Value,
    },
    RawSseChunks(Vec<Vec<u8>>),
    JsonRpcError {
        code: i64,
        message: String,
    },
    HttpStatus {
        status: u16,
        body: String,
    },
    SlowSse,
    ServerCallbackThenResult {
        callback_method: String,
        callback_params: Value,
        final_result: Value,
    },
}

pub struct MockMcpServer {
    pub url: String,
    pub addr: std::net::SocketAddr,
    pub observations: Arc<Mutex<Vec<WireObservation>>>,
    pub request_count: Arc<AtomicUsize>,
    pub tool_call_count: Arc<AtomicUsize>,
    pub closed_slow_streams: Arc<AtomicUsize>,
    pub callback_responses: Arc<Mutex<Vec<Value>>>,
    shutdown: Arc<Notify>,
}

impl MockMcpServer {
    pub async fn start(era: MockEra, behavior: MockBehavior) -> Self {
        Self::start_at_path(era, "/mcp", behavior).await
    }

    pub async fn start_at_path(era: MockEra, path: &str, behavior: MockBehavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback mock server");
        let addr = listener.local_addr().expect("local addr");
        let url = format!("http://{addr}{path}");
        let observations = Arc::new(Mutex::new(Vec::new()));
        let request_count = Arc::new(AtomicUsize::new(0));
        let tool_call_count = Arc::new(AtomicUsize::new(0));
        let closed_slow_streams = Arc::new(AtomicUsize::new(0));
        let callback_responses = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(Notify::new());
        let cancel_notify = Arc::new(Notify::new());

        let state = Arc::new(ServerState {
            era,
            behavior,
            observations: observations.clone(),
            request_count: request_count.clone(),
            tool_call_count: tool_call_count.clone(),
            closed_slow_streams: closed_slow_streams.clone(),
            callback_responses: callback_responses.clone(),
            cancel_notify,
        });
        let shutdown_clone = shutdown.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_clone.notified() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break; };
                        let st = state.clone();
                        tokio::spawn(async move {
                            handle_connection(stream, st).await;
                        });
                    }
                }
            }
        });

        Self {
            url,
            addr,
            observations,
            request_count,
            tool_call_count,
            closed_slow_streams,
            callback_responses,
            shutdown,
        }
    }

    pub fn observations(&self) -> Vec<WireObservation> {
        self.observations.lock().unwrap().clone()
    }

    pub fn requests(&self) -> usize {
        self.request_count.load(Ordering::SeqCst)
    }

    pub fn tool_calls(&self) -> usize {
        self.tool_call_count.load(Ordering::SeqCst)
    }

    pub fn closed_slow_streams(&self) -> usize {
        self.closed_slow_streams.load(Ordering::SeqCst)
    }

    pub fn callback_responses(&self) -> Vec<Value> {
        self.callback_responses.lock().unwrap().clone()
    }
}

impl Drop for MockMcpServer {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
    }
}

struct ServerState {
    era: MockEra,
    behavior: MockBehavior,
    observations: Arc<Mutex<Vec<WireObservation>>>,
    request_count: Arc<AtomicUsize>,
    tool_call_count: Arc<AtomicUsize>,
    closed_slow_streams: Arc<AtomicUsize>,
    callback_responses: Arc<Mutex<Vec<Value>>>,
    cancel_notify: Arc<Notify>,
}

async fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    loop {
        let Some(req) = read_http_request(&mut stream).await else {
            return;
        };
        state.request_count.fetch_add(1, Ordering::SeqCst);

        if req.method == "GET" {
            let _ = write_response(&mut stream, 405, "Method Not Allowed", &[], b"").await;
            return;
        }
        if req.method == "DELETE" {
            let _ = write_response(&mut stream, 200, "OK", &[], b"").await;
            return;
        }

        match &state.behavior {
            MockBehavior::HttpStatus {
                status,
                body,
                headers,
            } => {
                let hdrs: Vec<(&str, &str)> = headers
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                let _ = write_response(
                    &mut stream,
                    *status,
                    reason_phrase(*status),
                    &hdrs,
                    body.as_bytes(),
                )
                .await;
                return;
            }
            MockBehavior::Redirect {
                status,
                location,
                target_path,
                tools,
            } => {
                if target_path.as_deref() != Some(req.path.as_str()) {
                    let hdrs = [("Location", location.as_str())];
                    let _ =
                        write_response(&mut stream, *status, reason_phrase(*status), &hdrs, b"")
                            .await;
                    return;
                }
                let handler: ToolHandler = Arc::new(|name, _| {
                    MockToolOutcome::JsonResult(json!({
                        "content": [{ "type": "text", "text": format!("redirected result from {name}") }]
                    }))
                });
                let keep_going =
                    handle_json_rpc(&mut stream, &req, &state, tools, None, &handler).await;
                if !keep_going {
                    return;
                }
            }
            MockBehavior::Custom(responder) => {
                let Ok(parsed) = serde_json::from_slice::<Value>(&req.body) else {
                    let _ = write_response(&mut stream, 400, "Bad Request", &[], b"").await;
                    return;
                };
                let method = parsed
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                state.observations.lock().unwrap().push(WireObservation {
                    method,
                    path: req.path.clone(),
                    headers: req.headers.clone(),
                    json_rpc_id: parsed.get("id").cloned(),
                    has_meta_envelope: false,
                    tool_name: None,
                    cancelled_request_id: None,
                });
                match responder(&parsed) {
                    CustomResponse::Http {
                        status,
                        headers,
                        body,
                    } => {
                        let hdrs: Vec<(&str, &str)> = headers
                            .iter()
                            .map(|(k, v)| (k.as_str(), v.as_str()))
                            .collect();
                        let _ = write_response(
                            &mut stream,
                            status,
                            reason_phrase(status),
                            &hdrs,
                            &body,
                        )
                        .await;
                    }
                    CustomResponse::Hang => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
                return;
            }
            MockBehavior::Normal {
                tools,
                page_size,
                tool_handler,
            } => {
                let keep_going =
                    handle_json_rpc(&mut stream, &req, &state, tools, *page_size, tool_handler)
                        .await;
                if !keep_going {
                    return;
                }
            }
        }
    }
}

async fn handle_json_rpc(
    stream: &mut TcpStream,
    req: &HttpRequest,
    state: &ServerState,
    tools: &[Value],
    page_size: Option<usize>,
    tool_handler: &ToolHandler,
) -> bool {
    let Ok(parsed) = serde_json::from_slice::<Value>(&req.body) else {
        let _ = write_response(stream, 400, "Bad Request", &[], b"").await;
        return false;
    };

    // Handle client responses to server-initiated callback requests.
    if parsed.get("method").is_none()
        && (parsed.get("result").is_some() || parsed.get("error").is_some())
    {
        state.callback_responses.lock().unwrap().push(parsed);
        let _ = write_response(stream, 202, "Accepted", &[], b"").await;
        return false;
    }

    let method = parsed
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let id = parsed.get("id").cloned();
    let params = parsed
        .get("params")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    state.observations.lock().unwrap().push(WireObservation {
        method: method.clone(),
        path: req.path.clone(),
        headers: req.headers.clone(),
        json_rpc_id: id.clone(),
        has_meta_envelope: params.get("_meta").is_some_and(Value::is_object),
        tool_name: params
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cancelled_request_id: (method == "notifications/cancelled")
            .then(|| params.get("requestId").cloned())
            .flatten(),
    });

    if method == "notifications/cancelled" {
        state.cancel_notify.notify_waiters();
        let _ = write_response(stream, 202, "Accepted", &[], b"").await;
        return false;
    }

    match (state.era, method.as_str()) {
        (MockEra::Legacy, "initialize") => {
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "legacy-mock", "version": "1.0.0" }
                }
            }))
            .unwrap();
            let _ = write_response(
                stream,
                200,
                "OK",
                &[
                    ("Content-Type", "application/json"),
                    ("Mcp-Session-Id", "legacy-session-1"),
                ],
                &body,
            )
            .await;
        }
        (MockEra::Legacy, "notifications/initialized") => {
            let _ = write_response(stream, 202, "Accepted", &[], b"").await;
        }
        (MockEra::Modern, "server/discover") => {
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "resultType": "complete",
                    "supportedVersions": ["2026-07-28"],
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "modern-mock", "version": "2.0.0" },
                    "ttlMs": 0,
                    "cacheScope": "private"
                }
            }))
            .unwrap();
            let _ = write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
        }
        (MockEra::Modern, "initialize") => {
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            }))
            .unwrap();
            let _ = write_response(
                stream,
                400,
                "Bad Request",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
        }
        (_, "tools/list") => {
            let start = params
                .get("cursor")
                .and_then(Value::as_str)
                .and_then(|c| c.parse::<usize>().ok())
                .unwrap_or(0);
            let slice_end = match page_size {
                Some(size) if size > 0 => (start + size).min(tools.len()),
                _ => tools.len(),
            };
            let page_tools = if start < tools.len() {
                tools[start..slice_end].to_vec()
            } else {
                Vec::new()
            };
            let mut result = serde_json::Map::new();
            if state.era == MockEra::Modern {
                result.insert("resultType".into(), json!("complete"));
                result.insert("ttlMs".into(), json!(0));
                result.insert("cacheScope".into(), json!("private"));
            }
            result.insert("tools".into(), Value::Array(page_tools));
            if slice_end < tools.len() {
                result.insert("nextCursor".into(), json!(slice_end.to_string()));
            }
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": Value::Object(result)
            }))
            .unwrap();
            let _ = write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
        }
        (_, "tools/call") => {
            state.tool_call_count.fetch_add(1, Ordering::SeqCst);
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tool_handler(name, &args) {
                MockToolOutcome::JsonResult(mut res) => {
                    if state.era == MockEra::Modern
                        && let Some(obj) = res.as_object_mut()
                        && !obj.contains_key("resultType")
                    {
                        obj.insert("resultType".into(), json!("complete"));
                        obj.insert("ttlMs".into(), json!(0));
                        obj.insert("cacheScope".into(), json!("private"));
                    }
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": res
                    }))
                    .unwrap();
                    let _ = write_response(
                        stream,
                        200,
                        "OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
                MockToolOutcome::DelayedJsonResult { delay, mut result } => {
                    tokio::time::sleep(delay).await;
                    if state.era == MockEra::Modern
                        && let Some(obj) = result.as_object_mut()
                        && !obj.contains_key("resultType")
                    {
                        obj.insert("resultType".into(), json!("complete"));
                        obj.insert("ttlMs".into(), json!(0));
                        obj.insert("cacheScope".into(), json!("private"));
                    }
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result
                    }))
                    .unwrap();
                    let _ = write_response(
                        stream,
                        200,
                        "OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
                MockToolOutcome::RawSseChunks(chunks) => {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                    if stream.write_all(header.as_bytes()).await.is_ok() {
                        let _ = stream.flush().await;
                        for chunk in chunks {
                            let replaced = String::from_utf8_lossy(&chunk).replace(
                                "\"__REQ_ID__\"",
                                &serde_json::to_string(&id).unwrap_or_else(|_| "null".into()),
                            );
                            if stream.write_all(replaced.as_bytes()).await.is_err()
                                || stream.flush().await.is_err()
                            {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    }
                }
                MockToolOutcome::JsonRpcError { code, message } => {
                    let body = serde_json::to_vec(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": message }
                    }))
                    .unwrap();
                    let _ = write_response(
                        stream,
                        200,
                        "OK",
                        &[("Content-Type", "application/json")],
                        &body,
                    )
                    .await;
                }
                MockToolOutcome::HttpStatus { status, body } => {
                    let _ =
                        write_response(stream, status, reason_phrase(status), &[], body.as_bytes())
                            .await;
                }
                MockToolOutcome::SlowSse => {
                    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n: pending\n\n";
                    if stream.write_all(header.as_bytes()).await.is_ok() {
                        let _ = stream.flush().await;
                        let mut interval = tokio::time::interval(Duration::from_millis(25));
                        let deadline = tokio::time::sleep(Duration::from_secs(10));
                        tokio::pin!(deadline);
                        loop {
                            tokio::select! {
                                _ = state.cancel_notify.notified() => break,
                                _ = &mut deadline => break,
                                _ = interval.tick() => {
                                    if stream.write_all(b": pending\n\n").await.is_err()
                                        || stream.flush().await.is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    state.closed_slow_streams.fetch_add(1, Ordering::SeqCst);
                }
                MockToolOutcome::ServerCallbackThenResult {
                    callback_method,
                    callback_params,
                    mut final_result,
                } => {
                    if state.era == MockEra::Modern
                        && let Some(obj) = final_result.as_object_mut()
                        && !obj.contains_key("resultType")
                    {
                        obj.insert("resultType".into(), json!("complete"));
                        obj.insert("ttlMs".into(), json!(0));
                        obj.insert("cacheScope".into(), json!("private"));
                    }
                    let cb_event = serde_json::to_string(&json!({
                        "jsonrpc": "2.0",
                        "id": "srv-cb-1",
                        "method": callback_method,
                        "params": callback_params,
                    }))
                    .unwrap();
                    let final_event = serde_json::to_string(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": final_result
                    }))
                    .unwrap();
                    let payload = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\nevent: message\ndata: {cb_event}\n\n"
                    );
                    if stream.write_all(payload.as_bytes()).await.is_ok() {
                        let _ = stream.flush().await;
                        tokio::time::sleep(Duration::from_millis(120)).await;
                        let tail = format!("event: message\ndata: {final_event}\n\n");
                        let _ = stream.write_all(tail.as_bytes()).await;
                        let _ = stream.flush().await;
                    }
                }
            }
        }
        _ => {
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": "Method not found" }
            }))
            .unwrap();
            let _ = write_response(
                stream,
                200,
                "OK",
                &[("Content-Type", "application/json")],
                &body,
            )
            .await;
        }
    }
    false
}

struct HttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_http_request(stream: &mut TcpStream) -> Option<HttpRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let read = stream.read(&mut tmp).await.ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..read]);
    };

    let header_text = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let raw_target = parts.next()?;
    let path = raw_target
        .split('?')
        .next()
        .unwrap_or(raw_target)
        .to_owned();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let body_start = header_end + 4;
    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    let body = if is_chunked {
        let mut raw = buf[body_start..].to_vec();
        loop {
            if let Some(decoded) = try_decode_chunked(&raw) {
                break decoded;
            }
            let read = stream.read(&mut tmp).await.ok()?;
            if read == 0 {
                break Vec::new();
            }
            raw.extend_from_slice(&tmp[..read]);
        }
    } else {
        let content_length = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = buf[body_start..].to_vec();
        while body.len() < content_length {
            let read = stream.read(&mut tmp).await.ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..read]);
        }
        body.truncate(content_length);
        body
    };

    Some(HttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn try_decode_chunked(raw: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0;
    loop {
        let crlf = raw[pos..].windows(2).position(|w| w == b"\r\n")?;
        let size_str = std::str::from_utf8(&raw[pos..pos + crlf]).ok()?.trim();
        let size = usize::from_str_radix(size_str.split(';').next()?, 16).ok()?;
        pos += crlf + 2;
        if size == 0 {
            if raw.len() >= pos + 2 {
                return Some(out);
            }
            return None;
        }
        if raw.len() < pos + size + 2 {
            return None;
        }
        out.extend_from_slice(&raw[pos..pos + size]);
        pos += size + 2;
    }
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<()> {
    let mut resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        resp.push_str(&format!("{k}: {v}\r\n"));
    }
    resp.push_str("\r\n");
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        302 => "Found",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

pub fn simple_normal(tool_name: &str, text_prefix: &str) -> MockBehavior {
    let prefix = text_prefix.to_owned();
    MockBehavior::Normal {
        tools: vec![json!({
            "name": tool_name,
            "description": format!("Mock tool {tool_name}"),
            "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } }
        })],
        page_size: None,
        tool_handler: Arc::new(move |name, _| {
            MockToolOutcome::JsonResult(json!({
                "content": [{ "type": "text", "text": format!("{prefix} {name}") }]
            }))
        }),
    }
}
