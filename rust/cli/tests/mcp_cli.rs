use std::{
    fs,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};

async fn spawn_simple_modern_server() -> (String, Arc<AtomicUsize>, Arc<Notify>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/mcp");
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(Notify::new());

    let calls = tool_calls.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop.notified() => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    let calls = calls.clone();
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos;
                            }
                            let Ok(n) = stream.read(&mut tmp).await else { return; };
                            if n == 0 { return; }
                            buf.extend_from_slice(&tmp[..n]);
                        };
                        let headers = String::from_utf8_lossy(&buf[..header_end]);
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        let mut body = buf[header_end + 4..].to_vec();
                        while body.len() < content_len {
                            let Ok(n) = stream.read(&mut tmp).await else { return; };
                            if n == 0 { break; }
                            body.extend_from_slice(&tmp[..n]);
                        }
                        body.truncate(content_len);
                        let Ok(req) = serde_json::from_slice::<Value>(&body) else {
                            let _ = stream.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            return;
                        };
                        let id = req.get("id").cloned().unwrap_or(Value::Null);
                        let method = req["method"].as_str().unwrap_or("");
                        let result = match method {
                            "server/discover" => json!({
                                "resultType": "complete",
                                "supportedVersions": ["2026-07-28"],
                                "capabilities": { "tools": {} },
                                "serverInfo": { "name": "cli-mock", "version": "1.0.0" },
                                "ttlMs": 0,
                                "cacheScope": "private"
                            }),
                            "tools/list" => json!({
                                "resultType": "complete",
                                "ttlMs": 0,
                                "cacheScope": "private",
                                "tools": [{
                                    "name": "ping",
                                    "description": "Ping test",
                                    "inputSchema": { "type": "object" }
                                }]
                            }),
                            "tools/call" => {
                                calls.fetch_add(1, Ordering::SeqCst);
                                json!({
                                    "resultType": "complete",
                                    "ttlMs": 0,
                                    "cacheScope": "private",
                                    "content": [{ "type": "text", "text": "pong from cli mock" }]
                                })
                            }
                            _ => {
                                let resp_body = serde_json::to_vec(&json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "error": { "code": -32601, "message": "Method not found" }
                                })).unwrap();
                                let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp_body.len());
                                let _ = stream.write_all(header.as_bytes()).await;
                                let _ = stream.write_all(&resp_body).await;
                                return;
                            }
                        };
                        let resp_body = serde_json::to_vec(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": result
                        })).unwrap();
                        let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", resp_body.len());
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&resp_body).await;
                    });
                }
            }
        }
    });

    (url, tool_calls, shutdown)
}

fn run_cli(config_dir: &std::path::Path, args: &[&str]) -> (bool, Value) {
    let bin = env!("CARGO_BIN_EXE_vesicle-rust-dev");
    let output = Command::new(bin)
        .args(args)
        .env("VESICLE_CONFIG_DIR", config_dir)
        .env_remove("VESICLE_PROVIDERS_FILE")
        .env_remove("VESICLE_MCP_FILE")
        .output()
        .expect("run vesicle-rust-dev");
    let raw = if output.status.success() {
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let parsed = serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("invalid JSON from cli ({raw:?}): {err}"));
    (output.status.success(), parsed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_cli_subcommands_cover_add_list_validate_discover_call_and_remove() {
    let (url, tool_calls, shutdown) = spawn_simple_modern_server().await;
    let config_dir = tempdir().unwrap();
    let project_dir = tempdir().unwrap();

    // Seed .env with a synthetic secret so auth header expansion succeeds.
    fs::write(
        config_dir.path().join(".env"),
        "MCP_DEMO_TOKEN=synthetic-cli-secret\n",
    )
    .unwrap();

    // 1. Add server with bearer auth -> creates ${MCP_DEMO_TOKEN} reference.
    let entry = json!({
        "id": "demo",
        "url": url,
        "auth": "bearer",
        "negotiation": "auto"
    })
    .to_string();
    let (ok, added) = run_cli(config_dir.path(), &["mcp", "add", "--json", &entry]);
    assert!(ok, "mcp add failed: {added}");
    assert_eq!(added["serverId"], "demo");

    // 2. Validate passes.
    let (ok, validated) = run_cli(config_dir.path(), &["mcp", "validate"]);
    assert!(ok, "mcp validate failed: {validated}");
    assert_eq!(validated["ok"], true);
    assert_eq!(validated["serverCount"], 1);

    // 3. List redacts expanded secrets.
    let (ok, listed) = run_cli(config_dir.path(), &["mcp", "list"]);
    assert!(ok, "mcp list failed: {listed}");
    let listed_str = listed.to_string();
    assert!(!listed_str.contains("synthetic-cli-secret"));
    assert_eq!(
        listed["servers"][0]["headers"]["Authorization"],
        "<redacted>"
    );

    // 4. Discover connects and reports modern era + tool alias.
    let (ok, discovered) = run_cli(config_dir.path(), &["mcp", "discover"]);
    assert!(ok, "mcp discover failed: {discovered}");
    assert_eq!(discovered["statuses"][0]["connected"], true);
    assert_eq!(discovered["statuses"][0]["era"], "modern");
    assert_eq!(discovered["tools"][0]["function"]["name"], "mcp_demo_ping");

    // 5. Call in MANUAL without --allow-once fails closed without hitting server.
    let project_str = project_dir.path().to_str().unwrap();
    let (ok, denied) = run_cli(
        config_dir.path(),
        &[
            "mcp",
            "call",
            "mcp_demo_ping",
            "--project",
            project_str,
            "--permission-mode",
            "MANUAL",
        ],
    );
    assert!(ok);
    assert_eq!(denied["ok"], false);
    assert!(
        denied["content"]
            .as_str()
            .unwrap()
            .contains("Permission denied")
    );
    assert_eq!(tool_calls.load(Ordering::SeqCst), 0);

    // 6. Call in MANUAL with --allow-once succeeds.
    let (ok, allowed) = run_cli(
        config_dir.path(),
        &[
            "mcp",
            "call",
            "mcp_demo_ping",
            "--project",
            project_str,
            "--permission-mode",
            "MANUAL",
            "--allow-once",
        ],
    );
    assert!(ok);
    assert_eq!(allowed["ok"], true);
    assert_eq!(allowed["content"], "pong from cli mock");
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);

    // 7. Remove deletes server cleanly.
    let (ok, removed) = run_cli(config_dir.path(), &["mcp", "remove", "demo"]);
    assert!(ok, "mcp remove failed: {removed}");
    assert_eq!(removed["removedFile"], true);

    shutdown.notify_waiters();
}
