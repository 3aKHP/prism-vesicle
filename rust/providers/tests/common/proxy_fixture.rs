//! Real loopback TLS origin (`tests/fixtures/proxy/{ca.crt,leaf.crt,leaf.key}`)
//! + authenticating HTTP CONNECT proxy for offline proxy-boundary integration tests.
#![allow(dead_code)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener as StdTcpListener,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::tungstenite::{Message, accept};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProxyConnectEvent {
    pub authority: String,
    pub auth_present: bool,
    pub auth_valid: bool,
}

#[derive(Default)]
pub struct ProxyObserver {
    pub connects: AtomicUsize,
    pub plain_forwards: AtomicUsize,
    events: Mutex<Vec<ProxyConnectEvent>>,
}

impl ProxyObserver {
    pub fn connect_count(&self) -> usize {
        self.connects.load(Ordering::SeqCst)
    }

    pub fn plain_forward_count(&self) -> usize {
        self.plain_forwards.load(Ordering::SeqCst)
    }

    pub fn events(&self) -> Vec<ProxyConnectEvent> {
        self.events.lock().unwrap().clone()
    }

    pub fn reset(&self) {
        self.connects.store(0, Ordering::SeqCst);
        self.plain_forwards.store(0, Ordering::SeqCst);
        self.events.lock().unwrap().clear();
    }
}

pub struct ProxyFixture {
    pub proxy_url: String,
    pub bad_auth_proxy_url: String,
    pub no_auth_proxy_url: String,
    pub ca_pem: String,
    pub observer: Arc<ProxyObserver>,
    shutdown: Arc<AtomicBool>,
    proxy_task: JoinHandle<()>,
    origin_addr: std::net::SocketAddr,
}

impl ProxyFixture {
    pub async fn start() -> Self {
        Self::start_with_target(None).await
    }

    /// Start the authenticating proxy tunneling CONNECT traffic either to the
    /// built-in loopback TLS origin (`target_override == None`) or to an explicit
    /// loopback `(host, port)` target (for plain `ws://` / HTTP CONNECT tests).
    pub async fn start_with_target(target_override: Option<std::net::SocketAddr>) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let cert_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("tests")
            .join("fixtures")
            .join("proxy");
        let ca_pem = fs::read_to_string(cert_dir.join("ca.crt")).expect("read fixture ca.crt");
        let leaf_cert_pem =
            fs::read_to_string(cert_dir.join("leaf.crt")).expect("read fixture leaf.crt");
        let leaf_key_pem =
            fs::read_to_string(cert_dir.join("leaf.key")).expect("read fixture leaf.key");

        let certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(leaf_cert_pem.as_bytes())
                .map(|res| res.expect("parse fixture leaf cert"))
                .collect();
        let key =
            PrivateKeyDer::from_pem_slice(leaf_key_pem.as_bytes()).expect("parse fixture leaf key");
        let server_config = Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certs, key)
                .expect("build rustls ServerConfig"),
        );

        let shutdown = Arc::new(AtomicBool::new(false));
        let origin_listener = StdTcpListener::bind("127.0.0.1:0").expect("bind TLS origin");
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_shutdown = shutdown.clone();
        thread::spawn(move || {
            for incoming in origin_listener.incoming() {
                if origin_shutdown.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    break;
                };
                let cfg = server_config.clone();
                thread::spawn(move || {
                    handle_tls_origin_connection(stream, cfg);
                });
            }
        });

        let upstream_addr = target_override.unwrap_or(origin_addr);
        let observer = Arc::new(ProxyObserver::default());
        let observer_c = observer.clone();
        let good_auth = format!("Basic {}", BASE64_STANDARD.encode(b"proxy-user:proxy-pass"));

        let proxy_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind CONNECT proxy");
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let proxy_task = tokio::spawn(async move {
            loop {
                let Ok((client, _)) = proxy_listener.accept().await else {
                    break;
                };
                let obs = observer_c.clone();
                let auth = good_auth.clone();
                tokio::spawn(async move {
                    handle_proxy_client(client, upstream_addr, auth, obs).await;
                });
            }
        });

        Self {
            proxy_url: format!("http://proxy-user:proxy-pass@127.0.0.1:{proxy_port}"),
            bad_auth_proxy_url: format!("http://bad-user:bad-pass@127.0.0.1:{proxy_port}"),
            no_auth_proxy_url: format!("http://127.0.0.1:{proxy_port}"),
            ca_pem,
            observer,
            shutdown,
            proxy_task,
            origin_addr,
        }
    }
}

impl Drop for ProxyFixture {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(self.origin_addr);
        self.proxy_task.abort();
    }
}

async fn handle_proxy_client(
    mut client: TcpStream,
    upstream_addr: std::net::SocketAddr,
    good_auth: String,
    observer: Arc<ProxyObserver>,
) {
    let mut header_buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        match client.read(&mut byte).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                header_buf.push(byte[0]);
                if header_buf.ends_with(b"\r\n\r\n") || header_buf.len() >= 16 * 1024 {
                    break;
                }
            }
        }
    }
    let text = String::from_utf8_lossy(&header_buf);
    let mut lines = text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return;
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    let mut proxy_auth: Option<String> = None;
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("proxy-authorization") {
                proxy_auth = Some(value.trim().to_owned());
            } else if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let auth_present = proxy_auth.is_some();
    let auth_valid = proxy_auth.as_deref() == Some(good_auth.as_str());

    if method.eq_ignore_ascii_case("CONNECT") {
        observer.connects.fetch_add(1, Ordering::SeqCst);
        observer.events.lock().unwrap().push(ProxyConnectEvent {
            authority: target.to_owned(),
            auth_present,
            auth_valid,
        });
        if !auth_valid {
            let _ = client
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"probe\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = client.shutdown().await;
            return;
        }
        let Ok(mut upstream) = TcpStream::connect(upstream_addr).await else {
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        };
        if client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    } else {
        // Plain HTTP proxy forwarding (e.g. http://provider-http.test/v1/responses).
        // Drain request body before responding so Windows Winsock never emits WSAECONNRESET.
        if content_length > 0 {
            let mut body = vec![0u8; content_length];
            if client.read_exact(&mut body).await.is_err() {
                return;
            }
        }
        observer.plain_forwards.fetch_add(1, Ordering::SeqCst);
        if !auth_valid {
            let _ = client
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"probe\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = client.shutdown().await;
            return;
        }
        let body = json!({
            "id": "resp_plain_proxy",
            "object": "response",
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "plain-proxied-ok" }]
            }],
            "usage": { "input_tokens": 5, "output_tokens": 2, "total_tokens": 7 }
        })
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = client.write_all(response.as_bytes()).await;
        let _ = client.shutdown().await;
    }
}

/// Peekable wrapper over a TLS stream so we can inspect HTTP headers for
/// WebSocket upgrade and hand the exact buffered bytes to `tungstenite::accept_hdr`.
struct ReplayStream<S> {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: S,
}

impl<S: Read> Read for ReplayStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = std::io::Read::read(&mut self.prefix, buf)?;
        if n > 0 {
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl<S: Write> Write for ReplayStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn handle_tls_origin_connection(tcp: std::net::TcpStream, server_config: Arc<ServerConfig>) {
    let _ = tcp.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let _ = tcp.set_write_timeout(Some(std::time::Duration::from_secs(10)));
    let Ok(conn) = ServerConnection::new(server_config) else {
        return;
    };
    let mut tls = StreamOwned::new(conn, tcp);
    let mut header_bytes = Vec::with_capacity(512);
    let mut b = [0u8; 1];
    loop {
        match tls.read(&mut b) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                header_bytes.push(b[0]);
                if header_bytes.ends_with(b"\r\n\r\n") || header_bytes.len() >= 16 * 1024 {
                    break;
                }
            }
        }
    }

    let header_text = String::from_utf8_lossy(&header_bytes);
    let is_ws = header_text.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("upgrade:")
            && line.to_ascii_lowercase().contains("websocket")
    });

    if is_ws {
        let replay = ReplayStream {
            prefix: std::io::Cursor::new(header_bytes),
            inner: tls,
        };
        let Ok(mut ws) = accept(replay) else {
            return;
        };
        let mut seq = 0usize;
        while let Ok(msg) = ws.read() {
            match msg {
                Message::Text(text) => {
                    seq += 1;
                    let parsed: serde_json::Value =
                        serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
                    let is_prewarm =
                        parsed.get("generate").and_then(serde_json::Value::as_bool) == Some(false);
                    let resp_id = format!("resp_wss_{seq}");
                    let terminal = if is_prewarm {
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "object": "response",
                                "status": "completed",
                                "output": [],
                                "usage": { "input_tokens": 2, "output_tokens": 0, "total_tokens": 2 }
                            }
                        })
                    } else {
                        json!({
                            "type": "response.completed",
                            "response": {
                                "id": resp_id,
                                "object": "response",
                                "status": "completed",
                                "output": [{
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{ "type": "output_text", "text": format!("wss-proxied-{seq}") }]
                                }],
                                "usage": { "input_tokens": 10, "output_tokens": 4, "total_tokens": 14 }
                            }
                        })
                    };
                    if ws.send(Message::Text(terminal.to_string().into())).is_err() {
                        break;
                    }
                }
                Message::Ping(data) => {
                    let _ = ws.send(Message::Pong(data));
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        return;
    }

    // Parse Content-Length and read request body for HTTP JSON/SSE requests.
    let mut reader = BufReader::new(header_bytes.as_slice());
    let mut request_line = String::new();
    let _ = reader.read_line(&mut request_line);
    let mut content_length = 0usize;
    for line in header_text.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && tls.read_exact(&mut body_bytes).is_err() {
        return;
    }

    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
    if path.starts_with("/v1/responses") {
        let req_json: serde_json::Value =
            serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
        let want_stream = req_json.get("stream").and_then(serde_json::Value::as_bool) == Some(true);
        if want_stream {
            let sse = format!(
                "event: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
                json!({
                    "type": "response.output_text.delta",
                    "item_id": "msg_1",
                    "output_index": 0,
                    "content_index": 0,
                    "delta": "sse-proxied"
                }),
                json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_sse_proxied",
                        "object": "response",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": "sse-proxied" }]
                        }],
                        "usage": { "input_tokens": 11, "output_tokens": 3, "total_tokens": 14 }
                    }
                })
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = tls.write_all(resp.as_bytes());
            let _ = tls.flush();
        } else {
            let body = json!({
                "id": "resp_json_proxied",
                "object": "response",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "json-proxied" }]
                }],
                "usage": { "input_tokens": 9, "output_tokens": 2, "total_tokens": 11 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = tls.write_all(resp.as_bytes());
            let _ = tls.flush();
        }
        return;
    }

    let resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    let _ = tls.write_all(resp);
    let _ = tls.flush();
}
