//! S3 Slice 9: Comprehensive Cross-Domain Recovery & Full Real-Registry Host Assembly tests.
//!
//! All tests are offline and deterministic (loopback HTTP/MCP mock servers,
//! zero external network calls) and exercise the REAL `HostRuntime` and REAL
//! Registries (`vesicle-harness`, `vesicle-tools`, `vesicle-process`,
//! `vesicle-skills`, `vesicle-mcp`, `vesicle-providers`, `vesicle-subagents`,
//! `vesicle-quality`, `vesicle-stage`).

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};
use vesicle_agent_loop::RunPromptResult;
use vesicle_cli::host_runtime::{
    HostCompactionOptions, HostRuntime, HostRuntimeOptions, HostTurnOptions,
};
use vesicle_compact::{AutoCompactLimits, ModelLimits};
use vesicle_mcp::{McpConfig, McpNegotiationMode, McpServerConfig, McpTransport};
use vesicle_permissions::{
    PermissionMode, PermissionResolution, PermissionRuntimeOptions, timestamp,
};
use vesicle_providers::{ProviderAdapterConfig, ProviderProtocol, ResponsesProfile};
use vesicle_quality::{LiveTitleOutcome, QualityDecisionAction, QualityDecisionSettlement};
use vesicle_session::{SnapshotOptions, load_session_records, load_session_snapshot, title};
use vesicle_stage::{StartStageSessionOptions, start_stage_session};
use vesicle_subagents::{
    AgentExecutionMode, AgentMetadata, AgentSpec, AgentStatus, AgentStore, INTERRUPTED_ERROR,
};

// Valid 1x1 red PNG (68 bytes, matches corpus attachment PNG structure).
const VALID_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn corpus_dir() -> PathBuf {
    repo_root().join("tests/fixtures/migration/corpus")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn tree_hashes(root: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        let mut entries: Vec<_> = fs::read_dir(dir).expect("read dir").flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(format!("{rel}/"), "dir".to_owned());
                walk(base, &path, out);
            } else {
                let bytes = fs::read(&path).unwrap();
                out.insert(rel, sha256_hex(&bytes));
            }
        }
    }
    let mut map = BTreeMap::new();
    walk(root, root, &mut map);
    map
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap().flatten() {
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else {
            fs::copy(&src_path, &dst_path).unwrap();
        }
    }
}

/// Captured loopback HTTP request.
#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    body: Value,
}

type HandlerFn = Arc<dyn Fn(&str, &Value) -> (u16, Value) + Send + Sync>;

struct LoopbackServer {
    base_url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: Arc<Notify>,
    _runtime: tokio::runtime::Runtime,
}

impl LoopbackServer {
    fn start(handler: HandlerFn) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let requests: Arc<Mutex<Vec<CapturedRequest>>> = Arc::default();
        let shutdown = Arc::new(Notify::new());
        let (addr, reqs_clone, stop_clone) = (
            runtime.block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let reqs = Arc::clone(&requests);
                let stop = Arc::clone(&shutdown);
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = stop.notified() => break,
                            accepted = listener.accept() => {
                                let Ok((mut stream, _)) = accepted else { break; };
                                let reqs = Arc::clone(&reqs);
                                let handler = Arc::clone(&handler);
                                tokio::spawn(async move {
                                    let Some((path, body)) = read_http_request(&mut stream).await else {
                                        return;
                                    };
                                    let parsed = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
                                    reqs.lock().unwrap().push(CapturedRequest {
                                        path: path.clone(),
                                        body: parsed.clone(),
                                    });
                                    let (status, payload) = handler(&path, &parsed);
                                    let resp_bytes = serde_json::to_vec(&payload).unwrap();
                                    let reason = if status == 200 { "OK" } else { "Error" };
                                    let header = format!(
                                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        resp_bytes.len()
                                    );
                                    let _ = stream.write_all(header.as_bytes()).await;
                                    let _ = stream.write_all(&resp_bytes).await;
                                });
                            }
                        }
                    }
                });
                addr
            }),
            Arc::clone(&requests),
            Arc::clone(&shutdown),
        );
        Self {
            base_url: format!("http://{addr}"),
            requests: reqs_clone,
            shutdown: stop_clone,
            _runtime: runtime,
        }
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let request_line = head.lines().next()?;
    let path = request_line.split_whitespace().nth(1)?.to_owned();
    let content_len = head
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
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_len);
    Some((path, body))
}

fn spawn_mcp_image_server() -> (LoopbackServer, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&calls);
    let server = LoopbackServer::start(Arc::new(move |_path, req| {
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req["method"].as_str().unwrap_or("");
        let result = match method {
            "server/discover" => json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "mock-mcp-media", "version": "1.0.0" },
                "ttlMs": 0,
                "cacheScope": "private"
            }),
            "tools/list" => json!({
                "resultType": "complete",
                "ttlMs": 0,
                "cacheScope": "private",
                "tools": [{
                    "name": "render_chart",
                    "description": "Render a diagnostic PNG chart",
                    "inputSchema": {
                        "type": "object",
                        "properties": { "label": { "type": "string" } }
                    }
                }]
            }),
            "tools/call" => {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                json!({
                    "resultType": "complete",
                    "ttlMs": 0,
                    "cacheScope": "private",
                    "content": [
                        { "type": "text", "text": "Rendered chart OK." },
                        { "type": "image", "mimeType": "image/png", "data": VALID_PNG_BASE64 }
                    ]
                })
            }
            _ => {
                return (
                    200,
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "Method not found" }
                    }),
                );
            }
        };
        (
            200,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }),
        )
    }));
    (server, calls)
}

fn disabled_mcp_config() -> McpConfig {
    McpConfig {
        path: "disabled-mcp.yaml".to_owned(),
        enabled: false,
        servers: Vec::new(),
    }
}

fn mcp_config_for(url: &str) -> McpConfig {
    McpConfig {
        path: "mock-mcp.yaml".to_owned(),
        enabled: true,
        servers: vec![McpServerConfig {
            id: "mock".to_owned(),
            transport: McpTransport::StreamableHttp,
            url: format!("{url}/mcp"),
            enabled: true,
            negotiation: McpNegotiationMode::Modern,
            protocol_version: vesicle_mcp::DEFAULT_LEGACY_PROTOCOL_VERSION.to_owned(),
            supported_protocol_versions: vesicle_mcp::SUPPORTED_MODERN_PROTOCOL_VERSIONS
                .iter()
                .map(|v| (*v).to_owned())
                .collect(),
            timeout_seconds: 15.0,
            headers: Default::default(),
            tool_prefix: None,
            enabled_engines: Vec::new(),
            include_tools: Vec::new(),
            exclude_tools: Vec::new(),
        }],
    }
}

fn openai_chat_config(base_url: &str, vision_enabled: bool) -> ProviderAdapterConfig {
    let mut cfg = ProviderAdapterConfig::new(
        "mock-openai",
        ProviderProtocol::OpenAiChatCompatible,
        format!("{base_url}/v1"),
        "sk-mock-key",
        "gpt-mock",
    );
    cfg.streaming = false;
    cfg.vision_enabled = vision_enabled;
    cfg
}

fn gemini_config(base_url: &str, vision_enabled: bool) -> ProviderAdapterConfig {
    let mut cfg = ProviderAdapterConfig::new(
        "mock-gemini",
        ProviderProtocol::GeminiGenerateContent,
        format!("{base_url}/v1beta"),
        "gm-mock-key",
        "gemini-mock",
    );
    cfg.streaming = false;
    cfg.vision_enabled = vision_enabled;
    cfg
}

fn responses_config(base_url: &str) -> ProviderAdapterConfig {
    let mut cfg = ProviderAdapterConfig::new(
        "mock-responses",
        ProviderProtocol::OpenAiResponses,
        format!("{base_url}/v1"),
        "sk-mock-key",
        "gpt-5-mock",
    );
    cfg.streaming = false;
    cfg.vision_enabled = true;
    cfg.responses_profile = Some(ResponsesProfile::OpenAiPublic);
    cfg.remote_compact_capable = true;
    cfg
}

fn openai_text_response(id: &str, content: &str) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "finish_reason": "stop",
            "message": { "role": "assistant", "content": content }
        }],
        "usage": { "prompt_tokens": 120, "completion_tokens": 24, "total_tokens": 144 }
    })
}

fn openai_tool_call_response(id: &str, call_id: &str, name: &str, args: &Value) -> Value {
    json!({
        "id": id,
        "object": "chat.completion",
        "choices": [{
            "index": 0,
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args.to_string()
                    }
                }]
            }
        }],
        "usage": { "prompt_tokens": 140, "completion_tokens": 30, "total_tokens": 170 }
    })
}

fn responses_text_reply(id: &str, content: &str) -> Value {
    json!({
        "id": id,
        "status": "completed",
        "output": [{
            "type": "message",
            "id": format!("msg_{id}"),
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": content }]
        }],
        "usage": { "input_tokens": 800, "output_tokens": 40, "total_tokens": 840 }
    })
}

fn responses_tool_call_reply(id: &str, call_id: &str, name: &str, args: &Value) -> Value {
    json!({
        "id": id,
        "status": "completed",
        "output": [{
            "type": "function_call",
            "id": format!("fc_{id}"),
            "call_id": call_id,
            "name": name,
            "arguments": args.to_string()
        }],
        "usage": { "input_tokens": 200, "output_tokens": 30, "total_tokens": 230 }
    })
}

fn run_cli(config_dir: &Path, args: &[&str]) -> (bool, Value) {
    let bin = env!("CARGO_BIN_EXE_vesicle-rust-dev");
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("VESICLE_CONFIG_DIR", config_dir)
        .env("VESICLE_BUNDLED_ROOT", repo_root());
    for key in [
        "VESICLE_PROVIDERS_FILE",
        "VESICLE_MCP_FILE",
        "VESICLE_PROVIDER_PROXY",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "VESICLE_HOST_ASSETS_DIR",
        "VESICLE_PERMISSIONS_FILE",
        "VESICLE_QUALITY_FILE",
        "VESICLE_SETTINGS_FILE",
    ] {
        cmd.env_remove(key);
    }
    let output = cmd.output().expect("run vesicle-rust-dev");
    let raw = if output.status.success() {
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    let parsed = serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("invalid JSON from cli ({args:?}) ({raw:?}): {err}"));
    (output.status.success(), parsed)
}

#[test]
fn legacy_corpus_multi_domain_resume_and_continuation() {
    let corpus = corpus_dir();
    let corpus_before = tree_hashes(&corpus);
    let user_cfg = tempdir().unwrap();
    let (mcp_server, _) = spawn_mcp_image_server();

    let provider_server = LoopbackServer::start(Arc::new(|_path, _body| {
        (
            200,
            openai_text_response("resp-resume", "Continued cleanly."),
        )
    }));

    // 1. Verify unmigrated legacy fixture fails closed with loop.harness_mismatch.
    let unmigrated_dir = tempdir().unwrap();
    copy_dir_recursive(
        &corpus.join("migration-skill-host-state/project"),
        unmigrated_dir.path(),
    );
    {
        let mut host = HostRuntime::new(HostRuntimeOptions {
            project_root: unmigrated_dir.path().to_path_buf(),
            user_config_dir: user_cfg.path().to_path_buf(),
            bundle_dir: Some(repo_root()),
            engine: "etl".to_owned(),
            mcp_config_override: Some(mcp_config_for(&mcp_server.base_url)),
            mcp_session_id_for_persistence: Some("fixture".to_owned()),
            max_concurrent_subagents: None,
        })
        .unwrap();
        let err = host
            .run_turn(HostTurnOptions {
                session_id: Some("fixture".to_owned()),
                prompt: "Should fail closed before migration.".to_owned(),
                adapter_config: openai_chat_config(&provider_server.base_url, true),
                permission: PermissionRuntimeOptions::default(),
                permission_mode_override: None,
                context_window: None,
                auto_compact_limits: None,
                auto_compact_generation: None,
                tavily_api_key: Some("tvly-mock".to_owned()),
                tavily_base_url: None,
                enable_quality_guard: false,
                enable_auto_title: false,
            })
            .expect_err("unmigrated legacy harness mismatch must fail closed");
        assert_eq!(err.code, "loop.harness_mismatch");
        host.close();
    }

    // 2. Migrate and continue real multi-domain corpus fixtures through HostRuntime.
    let cases = [
        ("migration-skill-host-state", "etl", true),
        ("background-agent", "etl", false),
        ("background-process", "etl", false),
        ("compact-state", "etl", false),
        ("attachment", "etl", false),
    ];

    for (fixture_name, engine, has_project_skill) in cases {
        let work = tempdir().unwrap();
        copy_dir_recursive(&corpus.join(fixture_name).join("project"), work.path());
        if has_project_skill {
            fs::write(
                work.path().join(".vesicle/preferences.yaml"),
                "version: 1\nmcpOutputPersistence: true\nmcpOutputAutoTruncate: true\n",
            )
            .unwrap();
        }

        let work_str = work.path().to_string_lossy().into_owned();
        let (ok, migrated) = run_cli(
            user_cfg.path(),
            &["session", "migrate", &work_str, "fixture", "--confirm"],
        );
        assert!(ok, "migrate failed for {fixture_name}: {migrated}");

        let before_reqs = provider_server.captured().len();
        let mut host = HostRuntime::new(HostRuntimeOptions {
            project_root: work.path().to_path_buf(),
            user_config_dir: user_cfg.path().to_path_buf(),
            bundle_dir: Some(repo_root()),
            engine: engine.to_owned(),
            mcp_config_override: Some(mcp_config_for(&mcp_server.base_url)),
            mcp_session_id_for_persistence: Some("fixture".to_owned()),
            max_concurrent_subagents: None,
        })
        .unwrap();

        let outcome = host
            .run_turn(HostTurnOptions {
                session_id: Some("fixture".to_owned()),
                prompt: format!("Continue {fixture_name} cleanly."),
                adapter_config: openai_chat_config(&provider_server.base_url, true),
                permission: PermissionRuntimeOptions {
                    shell_exec_enabled: true,
                    ..PermissionRuntimeOptions::default()
                },
                permission_mode_override: None,
                context_window: None,
                auto_compact_limits: None,
                auto_compact_generation: None,
                tavily_api_key: Some("tvly-mock".to_owned()),
                tavily_base_url: None,
                enable_quality_guard: false,
                enable_auto_title: false,
            })
            .unwrap_or_else(|e| panic!("continuation failed for {fixture_name}: {e}"));

        assert!(
            matches!(outcome.result, RunPromptResult::Complete { .. }),
            "{fixture_name} should complete"
        );

        // Verify the outbound provider request carries the REAL full Registry tool
        // surface (not a hand-crafted mini subset!).
        let reqs = provider_server.captured();
        assert!(
            reqs.len() > before_reqs,
            "expected provider call for {fixture_name}"
        );
        let last_req = reqs.last().unwrap();
        let wire_tools: Vec<&str> = last_req.body["tools"]
            .as_array()
            .expect("wire tools array")
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();

        for required in [
            "read_file",
            "write_file",
            "read_instructions",
            "update_instructions",
            "activate_skill",
            "read_skill_resource",
            "run_skill_script",
            "mcp_mock_render_chart",
            "spawn_agent",
            "list_agents",
            "send_message",
            "interrupt_agent",
            "wait_agent",
            "shell_output",
            "shell_stop",
            "web_search",
            "web_fetch",
        ] {
            assert!(
                wire_tools.contains(&required),
                "{fixture_name}: missing real-Registry tool {required} in {wire_tools:?}"
            );
        }

        let system_text = last_req.body["messages"][0]["content"]
            .as_str()
            .unwrap_or_default();
        assert!(
            system_text.contains("<skill_catalog"),
            "{fixture_name}: system prompt must include live <skill_catalog>"
        );
        if has_project_skill {
            assert!(
                system_text.contains("fixture-skill"),
                "{fixture_name}: re-frozen project skill must appear in <skill_catalog>"
            );
            assert!(
                system_text.contains("MCP tool outputs"),
                "{fixture_name}: system prompt must include MCP output persistence hint when preference enabled"
            );
        } else {
            assert!(
                !system_text.contains("MCP tool outputs"),
                "{fixture_name}: MCP output persistence hint must be omitted when preference is disabled"
            );
        }

        let snapshot =
            load_session_snapshot(work.path(), "fixture", SnapshotOptions::default()).unwrap();
        assert_eq!(
            snapshot["messages"].as_array().unwrap().last().unwrap()["content"],
            "Continued cleanly."
        );
        host.close();
    }

    // Original tracked corpus directory must remain byte-for-byte untouched.
    assert_eq!(tree_hashes(&corpus), corpus_before);
}

#[test]
fn mcp_inline_image_persists_attachment_and_materializes_for_openai_and_gemini() {
    let work = tempdir().unwrap();
    let user_cfg = tempdir().unwrap();
    let (mcp_server, mcp_calls) = spawn_mcp_image_server();

    let turn_counter = Arc::new(AtomicUsize::new(0));
    let turn_ref = Arc::clone(&turn_counter);
    let provider_server = LoopbackServer::start(Arc::new(move |path, _body| {
        if path.contains("generateContent") {
            return (
                200,
                json!({
                    "candidates": [{
                        "finishReason": "STOP",
                        "content": {
                            "role": "model",
                            "parts": [{ "text": "Gemini saw the MCP image." }]
                        }
                    }],
                    "usageMetadata": { "promptTokenCount": 90, "candidatesTokenCount": 12, "totalTokenCount": 102 }
                }),
            );
        }
        let step = turn_ref.fetch_add(1, Ordering::SeqCst);
        if step == 0 {
            (
                200,
                openai_tool_call_response(
                    "resp-mcp-1",
                    "call-mcp-chart",
                    "mcp_mock_render_chart",
                    &json!({ "label": "arc-1" }),
                ),
            )
        } else {
            (
                200,
                openai_text_response("resp-mcp-2", "OpenAI saw the MCP chart."),
            )
        }
    }));

    let mut host = HostRuntime::new(HostRuntimeOptions {
        project_root: work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "etl".to_owned(),
        mcp_config_override: Some(mcp_config_for(&mcp_server.base_url)),
        mcp_session_id_for_persistence: Some("mcp-img-session".to_owned()),
        max_concurrent_subagents: None,
    })
    .unwrap();

    // Turn 1: OpenAI Chat invokes MCP tool returning inline PNG, then receives
    // the materialized image_url on round 2.
    let turn1 = host
        .run_turn(HostTurnOptions {
            session_id: Some("mcp-img-session".to_owned()),
            prompt: "Render and inspect the chart.".to_owned(),
            adapter_config: openai_chat_config(&provider_server.base_url, true),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .unwrap();
    assert!(matches!(turn1.result, RunPromptResult::Complete { .. }));
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 1);

    // Raw JSONL must NEVER contain inline base64 data!
    let raw_jsonl =
        fs::read_to_string(work.path().join(".vesicle/sessions/mcp-img-session.jsonl")).unwrap();
    assert!(
        !raw_jsonl.contains(VALID_PNG_BASE64),
        "inline base64 PNG must never be persisted in JSONL"
    );

    // Persisted tool record must carry both `mcpEvent` and durable `images` ref.
    let records = load_session_records(work.path(), "mcp-img-session").unwrap();
    let tool_rec = records
        .iter()
        .find(|r| r["role"] == "tool" && r["metadata"]["toolCallId"] == "call-mcp-chart")
        .expect("persisted MCP tool record");
    assert_eq!(tool_rec["metadata"]["mcpEvent"]["kind"], "mcp_tool");
    assert_eq!(tool_rec["metadata"]["mcpEvent"]["serverId"], "mock");
    assert_eq!(tool_rec["metadata"]["mcpEvent"]["imageCount"], 1);
    let persisted_images = tool_rec["metadata"]["images"]
        .as_array()
        .expect("images array");
    assert_eq!(persisted_images.len(), 1);
    assert_eq!(persisted_images[0]["mediaType"], "image/png");
    assert!(persisted_images[0].get("data").is_none());
    let attachment_rel = persisted_images[0]["path"].as_str().unwrap();
    assert!(work.path().join(attachment_rel).is_file());

    // OpenAI Chat round 2 must materialize the attachment onto an `image_url` part!
    let reqs = provider_server.captured();
    assert_eq!(reqs.len(), 2);
    let openai_round2 = &reqs[1].body;
    let openai_serialized = serde_json::to_string(openai_round2).unwrap();
    assert!(
        openai_serialized.contains(&format!("data:image/png;base64,{VALID_PNG_BASE64}")),
        "OpenAI round 2 must contain materialized image_url"
    );

    // Turn 2: Switch provider to Gemini on the SAME session; verify Gemini puts
    // `functionResponse` and `inlineData` in SEPARATE `Content` objects!
    let turn2 = host
        .run_turn(HostTurnOptions {
            session_id: Some("mcp-img-session".to_owned()),
            prompt: "Confirm what Gemini sees.".to_owned(),
            adapter_config: gemini_config(&provider_server.base_url, true),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .unwrap();
    assert!(matches!(turn2.result, RunPromptResult::Complete { .. }));

    let reqs = provider_server.captured();
    let gemini_req = reqs
        .iter()
        .find(|r| r.path.contains("generateContent"))
        .expect("captured Gemini request");
    let contents = gemini_req.body["contents"]
        .as_array()
        .expect("gemini contents");
    let mut saw_function_response = false;
    let mut saw_inline_data = false;
    for content in contents {
        let parts = content["parts"].as_array().unwrap();
        let has_fn_resp = parts.iter().any(|p| p.get("functionResponse").is_some());
        let has_inline = parts.iter().any(|p| {
            p.get("inlineData")
                .and_then(|d| d.get("data"))
                .and_then(Value::as_str)
                == Some(VALID_PNG_BASE64)
        });
        assert!(
            !(has_fn_resp && has_inline),
            "Gemini must NEVER mix functionResponse and inlineData in the same Content"
        );
        saw_function_response |= has_fn_resp;
        saw_inline_data |= has_inline;
    }
    assert!(
        saw_function_response,
        "expected Gemini functionResponse Content"
    );
    assert!(
        saw_inline_data,
        "expected separate Gemini multimodal inlineData Content"
    );

    host.close();
}

#[test]
fn subagent_permission_broker_relay_and_background_inbox_isolation() {
    let work = tempdir().unwrap();
    let user_cfg = tempdir().unwrap();

    // Parent & child share one loopback server distinguished by message contents.
    let parent_step = Arc::new(AtomicUsize::new(0));
    let deny_child_step = Arc::new(AtomicUsize::new(0));
    let allow_child_step = Arc::new(AtomicUsize::new(0));
    let p_ref = Arc::clone(&parent_step);
    let deny_c_ref = Arc::clone(&deny_child_step);
    let allow_c_ref = Arc::clone(&allow_child_step);

    let provider_server = LoopbackServer::start(Arc::new(move |_path, body| {
        // Children NEVER receive `spawn_agent` (no-recursion invariant).
        let is_parent = body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t["function"]["name"] == "spawn_agent"));
        let raw = body.to_string();

        if !is_parent {
            if raw.contains("CHILD_BG_COMPLETE") {
                return (
                    200,
                    openai_text_response("child-bg-done", "Background analysis finished."),
                );
            }
            if raw.contains("CHILD_WRITE_DENY") {
                if deny_c_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (
                        200,
                        openai_tool_call_response(
                            "child-deny-1",
                            "call-child-deny",
                            "write_file",
                            &json!({ "path": "workspace/denied.md", "content": "Must never land." }),
                        ),
                    );
                }
                return (
                    200,
                    openai_text_response("child-deny-2", "Understood, write was denied."),
                );
            }
            if raw.contains("CHILD_WRITE_ALLOW") {
                if allow_c_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (
                        200,
                        openai_tool_call_response(
                            "child-allow-1",
                            "call-child-allow",
                            "write_file",
                            &json!({ "path": "workspace/approved.md", "content": "Approved child output." }),
                        ),
                    );
                }
                return (
                    200,
                    openai_text_response("child-allow-2", "Approved write succeeded."),
                );
            }
            return (
                200,
                openai_text_response("child-summary", "Child summary ready."),
            );
        }

        let step = p_ref.fetch_add(1, Ordering::SeqCst);
        match step {
            0 => (
                200,
                openai_tool_call_response(
                    "parent-1",
                    "call-spawn-deny",
                    "spawn_agent",
                    &json!({
                        "profile": "general",
                        "description": "Denied child mutation",
                        "prompt": "CHILD_WRITE_DENY: write workspace/denied.md",
                        "mode": "foreground"
                    }),
                ),
            ),
            1 => (200, openai_text_response("parent-2", "Handled denial.")),
            2 => (
                200,
                openai_tool_call_response(
                    "parent-3",
                    "call-spawn-allow",
                    "spawn_agent",
                    &json!({
                        "profile": "general",
                        "description": "Approved child mutation",
                        "prompt": "CHILD_WRITE_ALLOW: write workspace/approved.md",
                        "mode": "foreground"
                    }),
                ),
            ),
            3 => (200, openai_text_response("parent-4", "Handled approval.")),
            4 => (
                200,
                openai_tool_call_response(
                    "parent-5",
                    "call-spawn-bg",
                    "spawn_agent",
                    &json!({
                        "profile": "research",
                        "description": "Background study",
                        "prompt": "CHILD_BG_COMPLETE: analyze themes",
                        "mode": "background"
                    }),
                ),
            ),
            _ => (
                200,
                openai_text_response("parent-6", "Background agent launched."),
            ),
        }
    }));

    let mut host = HostRuntime::new(HostRuntimeOptions {
        project_root: work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "etl".to_owned(),
        mcp_config_override: Some(disabled_mcp_config()),
        mcp_session_id_for_persistence: None,
        max_concurrent_subagents: None,
    })
    .unwrap();

    // Helper: run a parent turn under MANUAL permission mode while a concurrent
    // thread resolves the relayed child permission request on the shared parent broker.
    let broker = Arc::clone(host.permission_broker());
    let turn_opts = |prompt: &str| HostTurnOptions {
        session_id: Some("broker-session".to_owned()),
        prompt: prompt.to_owned(),
        adapter_config: openai_chat_config(&provider_server.base_url, false),
        permission: PermissionRuntimeOptions {
            mode: PermissionMode::Manual,
            ..PermissionRuntimeOptions::default()
        },
        permission_mode_override: Some(PermissionMode::Manual),
        context_window: None,
        auto_compact_limits: None,
        auto_compact_generation: None,
        tavily_api_key: None,
        tavily_base_url: None,
        enable_quality_guard: false,
        enable_auto_title: false,
    };

    // 1. Parent spawns child under MANUAL mode -> first parent's own `spawn_agent`
    //    pauses for permission (Mutate under MANUAL), then we approve `spawn_agent`
    //    so child runs and relays its `write_file` request to the parent broker!
    let paused_deny = host.run_turn(turn_opts("Spawn denied child.")).unwrap();
    let RunPromptResult::NeedsPermission {
        request: spawn_req, ..
    } = paused_deny.result
    else {
        panic!("expected NeedsPermission for spawn_agent under MANUAL mode");
    };
    assert_eq!(spawn_req.tool_name, "spawn_agent");

    let broker_for_deny = Arc::clone(&broker);
    let deny_relayer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(req) = broker_for_deny.active() {
                assert_eq!(req.tool_name, "write_file");
                assert!(
                    req.agent.is_some(),
                    "child request must carry PermissionAgent"
                );
                assert!(broker_for_deny.resolve(
                    &req.id,
                    PermissionResolution::Reject {
                        feedback: Some("Denied by parent broker".to_owned()),
                        resolved_at: timestamp(),
                    },
                ));
                return req;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("child write_file permission request was dropped!");
    });

    let deny_done = host
        .resolve_permission(
            "broker-session",
            &spawn_req.id,
            None,
            PermissionResolution::AllowOnce {
                resolved_at: timestamp(),
            },
            turn_opts(""),
        )
        .unwrap();
    let denied_child_req = deny_relayer.join().unwrap();
    assert_eq!(
        denied_child_req.agent.unwrap().parent_session_id,
        "broker-session"
    );
    assert!(matches!(deny_done.result, RunPromptResult::Complete { .. }));
    assert!(
        !work.path().join("workspace/denied.md").exists(),
        "denied child write_file must leave disk untouched"
    );

    // 2. Approval path: child relays write_file -> parent approves -> file written!
    let paused_allow = host.run_turn(turn_opts("Spawn approved child.")).unwrap();
    let RunPromptResult::NeedsPermission {
        request: spawn_req2,
        ..
    } = paused_allow.result
    else {
        panic!("expected NeedsPermission for second spawn_agent");
    };
    let broker_for_allow = Arc::clone(&broker);
    let allow_relayer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(req) = broker_for_allow.active() {
                assert_eq!(req.tool_name, "write_file");
                assert!(broker_for_allow.resolve(
                    &req.id,
                    PermissionResolution::AllowOnce {
                        resolved_at: timestamp(),
                    },
                ));
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("second child write_file permission request was dropped!");
    });

    let allow_done = host
        .resolve_permission(
            "broker-session",
            &spawn_req2.id,
            None,
            PermissionResolution::AllowOnce {
                resolved_at: timestamp(),
            },
            turn_opts(""),
        )
        .unwrap();
    allow_relayer.join().unwrap();
    assert!(matches!(
        allow_done.result,
        RunPromptResult::Complete { .. }
    ));
    assert_eq!(
        fs::read_to_string(work.path().join("workspace/approved.md")).unwrap(),
        "Approved child output."
    );

    // 3. Background child completion -> distinct `<subagent-results>` packet,
    //    exactly-once across restart!
    let bg_turn = host
        .run_turn(HostTurnOptions {
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: Some(PermissionMode::Momentum),
            ..turn_opts("Launch background researcher.")
        })
        .unwrap();
    assert!(matches!(bg_turn.result, RunPromptResult::Complete { .. }));

    // Wait for background agent to land its inbox entry.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let inbox = host
            .agent_manager()
            .store()
            .list_inbox("broker-session", None)
            .unwrap();
        if !inbox.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    let first_delivery = host
        .deliver_background_agents("broker-session", true)
        .unwrap();
    assert_eq!(first_delivery.delivered_record_uuids.len(), 1);
    assert!(first_delivery.packets[0].starts_with("<subagent-results>"));
    assert!(first_delivery.packets[0].contains("Background analysis finished."));

    // Re-delivering is a no-op (exactly-once).
    let second_delivery = host
        .deliver_background_agents("broker-session", true)
        .unwrap();
    assert!(second_delivery.delivered_record_uuids.is_empty());

    let records = load_session_records(work.path(), "broker-session").unwrap();
    let subagent_packets: Vec<_> = records
        .iter()
        .filter(|r| r["metadata"]["kind"] == "subagent-results")
        .collect();
    assert_eq!(subagent_packets.len(), 1);
    assert_eq!(subagent_packets[0]["role"], "user");
    host.close();

    // 4. Plant an in-flight background child across restart -> must recover as
    //    explicitly interrupted (NEVER auto-resumed!).
    let store = AgentStore::new(work.path());
    store
        .save(&AgentMetadata {
            spec: AgentSpec {
                profile_id: "researcher".to_owned(),
                description: "In-flight before crash".to_owned(),
                prompt: "Still running".to_owned(),
                mode: AgentExecutionMode::Background,
                parent_session_id: "broker-session".to_owned(),
                parent_tool_call_id: "call-inflight".to_owned(),
                delegation: None,
                delegation_failure: None,
            },
            run_id: "run_inflight_crash".to_owned(),
            handle: "researcher-99".to_owned(),
            status: AgentStatus::Running,
            created_at: timestamp(),
            updated_at: timestamp(),
            child_session_id: None,
            result: None,
            error: None,
            usage: None,
            tool_uses: None,
            recovery_complete: None,
            attempts: None,
            error_category: None,
        })
        .unwrap();

    let restarted = HostRuntime::new(HostRuntimeOptions {
        project_root: work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "etl".to_owned(),
        mcp_config_override: Some(disabled_mcp_config()),
        mcp_session_id_for_persistence: None,
        max_concurrent_subagents: None,
    })
    .unwrap();
    assert_eq!(restarted.recovered_agents().len(), 1);
    let recovered = &restarted.recovered_agents()[0];
    assert_eq!(recovered.run_id, "run_inflight_crash");
    assert_eq!(recovered.status, AgentStatus::Failed);
    assert_eq!(recovered.error.as_deref(), Some(INTERRUPTED_ERROR));
    assert!(recovered.is_restart_interrupted());
    restarted.close();
}

#[test]
fn active_skill_mount_compaction_reattach_and_remote_compact() {
    let work = tempdir().unwrap();
    let user_cfg = tempdir().unwrap();

    // Create a real project Skill with a reference file.
    let skill_dir = work.path().join(".agents/skills/world-bible");
    fs::create_dir_all(skill_dir.join("references")).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: world-bible\ndescription: World-building consistency rules.\n---\nAlways preserve faction names verbatim.\n",
    )
    .unwrap();
    fs::write(
        skill_dir.join("references/glossary.md"),
        "Citadel: Northern fortress of glass.\n",
    )
    .unwrap();

    let compact_hits = Arc::new(AtomicUsize::new(0));
    let compact_hits_ref = Arc::clone(&compact_hits);
    let step_queue: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::from([
        // Turn 1, round 1: activate_skill
        responses_tool_call_reply(
            "resp-s1",
            "call-act",
            "activate_skill",
            &json!({ "name": "world-bible" }),
        ),
        // Turn 1, round 2: read_file through read-only skills/ mount
        responses_tool_call_reply(
            "resp-s2",
            "call-read-mount",
            "read_file",
            &json!({ "path": "skills/world-bible/references/glossary.md" }),
        ),
        // Turn 1, round 3: write_file to skills/ mount (must be rejected read-only!)
        responses_tool_call_reply(
            "resp-s3",
            "call-write-mount",
            "write_file",
            &json!({ "path": "skills/world-bible/references/glossary.md", "content": "HACKED" }),
        ),
        // Turn 1, round 4: final answer
        responses_text_reply("resp-s4", "Verified world-bible skill and read-only mount."),
        // Manual compaction portable summary call
        responses_text_reply(
            "resp-summary-manual",
            "<summary>World-bible verified and glossary inspected.</summary>",
        ),
        // Turn 2: add new history after manual compaction so auto-compact has turns to evict
        responses_text_reply(
            "resp-turn2-draft",
            &format!("Drafted Citadel opening scene. {}", "Detail. ".repeat(400)),
        ),
        // Auto-compaction portable summary call
        responses_text_reply(
            "resp-summary-auto",
            "<summary>Auto-compacted after second turn.</summary>",
        ),
        // Turn 3 final answer after auto-compaction
        responses_text_reply("resp-turn3", "Continued cleanly after auto-compaction."),
    ])));
    let queue_ref = Arc::clone(&step_queue);

    let provider_server = LoopbackServer::start(Arc::new(move |path, _body| {
        if path.ends_with("/responses/compact") {
            let n = compact_hits_ref.fetch_add(1, Ordering::SeqCst) + 1;
            return (
                200,
                json!({
                    "id": format!("cmp_{n}"),
                    "object": "response.compaction",
                    "output": [{
                        "type": "compaction",
                        "id": format!("cmp_item_{n}"),
                        "encrypted_content": format!("enc_remote_state_{n}")
                    }],
                    "usage": { "input_tokens": 500, "output_tokens": 50, "total_tokens": 550 }
                }),
            );
        }
        let next = queue_ref
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| responses_text_reply("resp-fallback", "Fallback response."));
        (200, next)
    }));

    let mut host = HostRuntime::new(HostRuntimeOptions {
        project_root: work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "etl".to_owned(),
        mcp_config_override: Some(disabled_mcp_config()),
        mcp_session_id_for_persistence: None,
        max_concurrent_subagents: None,
    })
    .unwrap();

    // Turn 1: activate skill + read mount + attempt write to mount.
    let turn1 = host
        .run_turn(HostTurnOptions {
            session_id: Some("skill-compact-session".to_owned()),
            prompt: "Use world-bible skill and inspect its glossary.".to_owned(),
            adapter_config: responses_config(&provider_server.base_url),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: Some(32_000.0),
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .unwrap();
    assert!(matches!(turn1.result, RunPromptResult::Complete { .. }));

    let records = load_session_records(work.path(), "skill-compact-session").unwrap();
    let act_rec = records
        .iter()
        .find(|r| r["role"] == "tool" && r["metadata"]["toolCallId"] == "call-act")
        .expect("activate_skill tool record");
    assert_eq!(act_rec["metadata"]["ok"], true);
    assert_eq!(
        act_rec["metadata"]["skillEvent"]["kind"],
        "skill_activation"
    );
    assert_eq!(act_rec["metadata"]["skillEvent"]["name"], "world-bible");

    let read_mount_rec = records
        .iter()
        .find(|r| r["role"] == "tool" && r["metadata"]["toolCallId"] == "call-read-mount")
        .expect("read_file mount record");
    assert_eq!(read_mount_rec["metadata"]["ok"], true);
    assert!(
        read_mount_rec["content"]
            .as_str()
            .unwrap()
            .contains("Northern fortress of glass")
    );

    let write_mount_rec = records
        .iter()
        .find(|r| r["role"] == "tool" && r["metadata"]["toolCallId"] == "call-write-mount")
        .expect("write_file mount record");
    assert_eq!(
        write_mount_rec["metadata"]["ok"], false,
        "writes to read-only skills/ mount must be rejected"
    );
    assert_eq!(
        fs::read_to_string(skill_dir.join("references/glossary.md")).unwrap(),
        "Citadel: Northern fortress of glass.\n"
    );

    // Manual compaction with live `prepare_skill_compaction_reattach` + `ResponsesNativeCompactionHook`.
    let manual_compact = host
        .compact_session(
            "skill-compact-session",
            HostCompactionOptions {
                adapter_config: responses_config(&provider_server.base_url),
                instructions: Some("Keep faction rules.".to_owned()),
                context_window: Some(32_000.0),
                enable_remote_compact: true,
                summary_override: None,
            },
        )
        .unwrap();
    assert!(
        compact_hits.load(Ordering::SeqCst) >= 1,
        "expected /responses/compact hit"
    );
    let manual_checkpoint_rec = manual_compact.snapshot["records"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r["metadata"]["kind"] == "compact-checkpoint-v1")
        .expect("persisted compact-checkpoint-v1 record");
    assert!(
        manual_checkpoint_rec["metadata"]["checkpoint"]["nativeProjection"].is_object(),
        "manual compact should persist nativeProjection from ResponsesNativeCompactionHook: {}",
        manual_checkpoint_rec["metadata"]["checkpoint"]
    );
    let replacements = manual_checkpoint_rec["metadata"]["checkpoint"]["replacementMessages"]
        .as_array()
        .expect("replacementMessages");
    assert!(
        replacements.iter().any(|msg| {
            msg["kind"] == "skill-activation-reattach"
                && msg["content"].as_str().is_some_and(|c| {
                    c.contains("[skill_activation name=\"world-bible\"")
                        && c.contains("status=\"reattached\"")
                })
        }),
        "manual compaction must reattach active world-bible skill: {replacements:?}"
    );

    // Turn 2: produce new post-checkpoint history so auto-compaction has a turn to evict.
    let turn2 = host
        .run_turn(HostTurnOptions {
            session_id: Some("skill-compact-session".to_owned()),
            prompt: "Draft the Citadel opening scene.".to_owned(),
            adapter_config: responses_config(&provider_server.base_url),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: Some(128_000.0),
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .unwrap();
    assert!(matches!(turn2.result, RunPromptResult::Complete { .. }));

    // Turn 3: trigger pre-turn automatic compaction deterministically
    // (`soft_trigger = 0.05 * 128_000 = 6_400`, well below the real ETL prompt +
    // Turn 2 draft; `hard_ceiling = 124_000`, well above it).
    let turn3 = host
        .run_turn(HostTurnOptions {
            session_id: Some("skill-compact-session".to_owned()),
            prompt: "Now continue drafting the Citadel arc.".to_owned(),
            adapter_config: responses_config(&provider_server.base_url),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: Some(128_000.0),
            auto_compact_limits: Some(ModelLimits {
                context_window: Some(128_000.0),
                max_output_tokens: Some(4_000.0),
                auto_compact: Some(AutoCompactLimits {
                    enabled: Some(true),
                    threshold: Some(0.05),
                    reserve_output_tokens: Some(4_000.0),
                }),
            }),
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .unwrap();
    assert!(matches!(turn3.result, RunPromptResult::Complete { .. }));
    assert!(
        compact_hits.load(Ordering::SeqCst) >= 2,
        "auto-compaction must also invoke ResponsesNativeCompactionHook"
    );

    let raw_jsonl = fs::read_to_string(
        work.path()
            .join(".vesicle/sessions/skill-compact-session.jsonl"),
    )
    .unwrap();
    assert!(
        !raw_jsonl.contains("compaction_trigger"),
        "compaction_trigger sentinel must NEVER enter session JSONL"
    );

    let snapshot = load_session_snapshot(
        work.path(),
        "skill-compact-session",
        SnapshotOptions::default(),
    )
    .unwrap();
    let messages = snapshot["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|m| {
            m["kind"] == "skill-activation-reattach"
                && m["content"].as_str().is_some_and(|c| {
                    c.contains("[skill_activation name=\"world-bible\"")
                        && c.contains("status=\"reattached\"")
                })
        }),
        "projected history after auto-compaction must preserve reattached skill"
    );
    assert_eq!(
        messages.last().unwrap()["content"],
        "Continued cleanly after auto-compaction."
    );
    host.close();
}

#[test]
fn quality_recovery_live_benchmark_stage_zero_tools_and_live_title() {
    let corpus = corpus_dir();
    let user_cfg = tempdir().unwrap();

    // 1. Quality pending recovery & settlement from corpus `pending-quality` and `quality-decision` fixtures.
    {
        let pq_work = tempdir().unwrap();
        copy_dir_recursive(&corpus.join("pending-quality/project"), pq_work.path());
        let pq_host = HostRuntime::new(HostRuntimeOptions {
            project_root: pq_work.path().to_path_buf(),
            user_config_dir: user_cfg.path().to_path_buf(),
            bundle_dir: Some(repo_root()),
            engine: "runtime".to_owned(),
            mcp_config_override: Some(disabled_mcp_config()),
            mcp_session_id_for_persistence: None,
            max_concurrent_subagents: None,
        })
        .unwrap();
        let pq_recovered = pq_host.recover_pending_quality("fixture").unwrap();
        assert!(
            pq_recovered.rewrite.is_some(),
            "expected pendingQualityRewrite in pending-quality"
        );
        assert!(pq_recovered.decision.is_none());
        pq_host.close();

        let q_work = tempdir().unwrap();
        copy_dir_recursive(&corpus.join("quality-decision/project"), q_work.path());
        let host = HostRuntime::new(HostRuntimeOptions {
            project_root: q_work.path().to_path_buf(),
            user_config_dir: user_cfg.path().to_path_buf(),
            bundle_dir: Some(repo_root()),
            engine: "runtime".to_owned(),
            mcp_config_override: Some(disabled_mcp_config()),
            mcp_session_id_for_persistence: None,
            max_concurrent_subagents: None,
        })
        .unwrap();

        let recovered = host.recover_pending_quality("fixture").unwrap();
        assert!(
            recovered.decision.is_some(),
            "expected pendingQualityDecision in quality-decision"
        );

        let settled = host
            .settle_quality_decision("fixture", QualityDecisionAction::Accept, None)
            .unwrap();
        assert!(matches!(
            settled,
            QualityDecisionSettlement::Accepted { .. }
        ));

        let after_recover = host.recover_pending_quality("fixture").unwrap();
        assert!(
            after_recover.decision.is_none(),
            "settled quality decision must clear pendingQualityDecision"
        );
        host.close();
    }

    // 2. Stage Engine strict zero-tool invariant (even with MCP + Skills + Tavily + shell enabled!)
    //    AND Live Title Generation + manual-title precedence.
    let (mcp_server, _) = spawn_mcp_image_server();
    let provider_server = LoopbackServer::start(Arc::new(|_path, body| {
        let raw = body.to_string();
        if raw.contains("Generate one concise conversation title") {
            return (200, openai_text_response("resp-title", "Lantern Gate Dawn"));
        }
        (
            200,
            openai_text_response(
                "resp-stage",
                "The rain tapped softly against the lantern glass as Lin stepped into the courtyard.",
            ),
        )
    }));

    let stage_work = tempdir().unwrap();
    // Plant a project Skill to prove Stage excludes even project-scoped Skills!
    let stage_skill = stage_work.path().join(".agents/skills/ignored-in-stage");
    fs::create_dir_all(&stage_skill).unwrap();
    fs::write(
        stage_skill.join("SKILL.md"),
        "---\nname: ignored-in-stage\ndescription: Must never appear in Stage.\n---\nBody.\n",
    )
    .unwrap();
    fs::create_dir_all(stage_work.path().join("source_materials")).unwrap();
    fs::write(
        stage_work.path().join("source_materials/character.md"),
        "# Character: Lin\nQuiet archivist of the northern lantern court.\n",
    )
    .unwrap();
    fs::write(
        stage_work.path().join("source_materials/scenario.md"),
        "# Scenario: Rain at the Gate\nMidnight arrival during the autumn storm.\n",
    )
    .unwrap();

    let started = start_stage_session(&StartStageSessionOptions {
        root_dir: stage_work.path(),
        user_config_dir: user_cfg.path(),
        bundle_root: &repo_root(),
        character_path: "source_materials/character.md",
        scenario_path: "source_materials/scenario.md",
        provider: "openai-chat-compatible",
        provider_id: "mock-openai",
        model: "gpt-mock",
        permission_mode: PermissionMode::Momentum,
        reasoning_tier: None,
        session_id: Some("stage-cross-domain"),
    })
    .unwrap();

    let mut stage_host = HostRuntime::new(HostRuntimeOptions {
        project_root: stage_work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "stage".to_owned(),
        mcp_config_override: Some(mcp_config_for(&mcp_server.base_url)),
        mcp_session_id_for_persistence: Some(started.session_id.clone()),
        max_concurrent_subagents: None,
    })
    .unwrap();
    assert!(
        stage_host.mcp_registry().is_none(),
        "Stage must never connect MCP servers"
    );

    let stage_turn = stage_host
        .run_turn(HostTurnOptions {
            session_id: Some(started.session_id.clone()),
            prompt: "I knock on the iron gate.".to_owned(),
            adapter_config: openai_chat_config(&provider_server.base_url, true),
            permission: PermissionRuntimeOptions {
                shell_exec_enabled: true,
                ..PermissionRuntimeOptions::default()
            },
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: Some("tvly-mock".to_owned()),
            tavily_base_url: None,
            enable_quality_guard: true,
            enable_auto_title: true,
        })
        .unwrap();

    assert!(matches!(
        stage_turn.result,
        RunPromptResult::Complete { .. }
    ));
    assert!(
        stage_turn.tool_names.is_empty(),
        "Stage MUST have zero model-visible tools"
    );
    assert_eq!(
        stage_turn.title_outcome,
        Some(LiveTitleOutcome::Published {
            title: "Lantern Gate Dawn".to_owned()
        })
    );

    // Check outbound HTTP request for the Stage narrative turn (first request).
    let reqs = provider_server.captured();
    let stage_req = &reqs[0].body;
    assert!(
        stage_req.get("tools").is_none()
            || stage_req["tools"].as_array().is_some_and(Vec::is_empty),
        "Stage outbound wire request must carry zero tools: {stage_req}"
    );
    let stage_sys = stage_req["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        stage_sys.contains("Quiet archivist"),
        "Stage prompt must include frozen character context"
    );
    assert!(
        !stage_sys.contains("ignored-in-stage"),
        "Stage prompt must NOT include Skills"
    );

    // Manual title must strictly supersede live auto-title generation!
    title::set_session_title(stage_work.path(), &started.session_id, "Manual Gate Title").unwrap();
    let second_turn = stage_host
        .run_turn(HostTurnOptions {
            session_id: Some(started.session_id.clone()),
            prompt: "Lin looks up from the ledger.".to_owned(),
            adapter_config: openai_chat_config(&provider_server.base_url, true),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: true,
        })
        .unwrap();
    assert_eq!(second_turn.title_outcome, Some(LiveTitleOutcome::Skipped));
    let records = load_session_records(stage_work.path(), &started.session_id).unwrap();
    assert_eq!(
        title::project_session_title(&records)
            .and_then(|t| t.get("title").and_then(Value::as_str).map(str::to_owned))
            .as_deref(),
        Some("Manual Gate Title")
    );
    stage_host.close();

    // 3. Live Quality Benchmark via `vesicle-rust-dev quality benchmark --allow-live`
    //    WITHOUT `--fixture-responses`, exercising the real `CoreProviderAdapter` wire path!
    let pass_body = json!({
        "schema": "quality-judge-result/v1",
        "verdict": "pass",
        "confidence": 0.98,
        "findings": []
    })
    .to_string();
    let judge_server = LoopbackServer::start(Arc::new(move |_path, _body| {
        (200, openai_text_response("resp-judge", &pass_body))
    }));
    let bench_cfg = tempdir().unwrap();
    fs::write(
        bench_cfg.path().join("providers.yaml"),
        format!(
            "default:\n  provider: bench\n  model: judge-mock\n\nproviders:\n  bench:\n    protocol: openai-chat-compatible\n    baseUrl: {}/v1\n    apiKeyEnv: BENCH_API_KEY\n    defaultModel: judge-mock\n    models:\n      - id: judge-mock\n",
            judge_server.base_url
        ),
    )
    .unwrap();
    fs::write(
        bench_cfg.path().join(".env"),
        "BENCH_API_KEY=sk-bench-live\n",
    )
    .unwrap();

    let bench_dir = tempdir().unwrap();
    let plan_path = bench_dir.path().join("plan.json");
    let corpus_path = bench_dir.path().join("corpus.jsonl");
    let output_path = bench_dir.path().join("out.jsonl");
    let report_path = bench_dir.path().join("report.json");
    fs::write(
        &plan_path,
        json!({
            "schema": "quality-judge-benchmark-plan/v1",
            "runId": "live-wire-bench",
            "policy": {
                "repeatsPerCase": 1,
                "confidenceInterval": "wilson-95",
                "majorSlices": ["genre"],
                "minimumSliceN": 1,
                "requestCap": 4,
                "tokenCap": 100000,
                "costCapUsd": 5.0,
                "maxInputTokensPerRequest": 2000,
                "judgeTimeoutMs": 15000,
                "minimumIntervalMs": 0,
                "goNoGo": {
                    "minimumRecall": 0.9,
                    "maximumFalseRewriteRate": 0.05,
                    "minimumAgreement": 0.9,
                    "maximumInvalidRate": 0.05,
                    "maximumP95LatencyMs": 15000
                },
                "earlyStop": {
                    "minimumEvaluations": 5,
                    "invalidRate": 0.5,
                    "timeoutRate": 0.5,
                    "falseRewriteRate": 0.5
                }
            },
            "models": [{
                "providerAlias": "bench",
                "modelId": "judge-mock",
                "pricing": {
                    "inputUsdPerMillionTokens": 1.0,
                    "outputUsdPerMillionTokens": 2.0
                }
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &corpus_path,
        format!(
            "{}\n",
            json!({
                "caseId": "case-1",
                "text": "The rain settled across the slate roof without hurry.",
                "targetType": "narrative-prose",
                "genre": "noir",
                "modelFamily": "bench",
                "lengthBucket": "short",
                "pov": "third",
                "expectedVerdict": "pass",
                "expectedRuleIds": []
            })
        ),
    )
    .unwrap();

    let (ok, bench_out) = run_cli(
        bench_cfg.path(),
        &[
            "quality",
            "benchmark",
            "--allow-live",
            "--plan",
            &plan_path.to_string_lossy(),
            "--corpus",
            &corpus_path.to_string_lossy(),
            "--output",
            &output_path.to_string_lossy(),
            "--report",
            &report_path.to_string_lossy(),
            "--project",
            &repo_root().to_string_lossy(),
        ],
    );
    assert!(ok, "live quality benchmark failed: {bench_out}");
    assert_eq!(bench_out["runId"], "live-wire-bench");
    assert_eq!(bench_out["evaluations"], 1);
    assert!(output_path.is_file());
    assert!(report_path.is_file());
    assert_eq!(judge_server.captured().len(), 1);
}

#[test]
fn mcp_permission_pause_zero_wire_calls_on_parent_and_child() {
    let work = tempdir().unwrap();
    let user_cfg = tempdir().unwrap();
    let (mcp_server, mcp_calls) = spawn_mcp_image_server();

    let parent_step = Arc::new(AtomicUsize::new(0));
    let child_deny_step = Arc::new(AtomicUsize::new(0));
    let child_allow_step = Arc::new(AtomicUsize::new(0));
    let p_ref = Arc::clone(&parent_step);
    let cd_ref = Arc::clone(&child_deny_step);
    let ca_ref = Arc::clone(&child_allow_step);

    let provider_server = LoopbackServer::start(Arc::new(move |_path, body| {
        let is_parent = body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t["function"]["name"] == "spawn_agent"));
        let raw = body.to_string();

        if !is_parent {
            if raw.contains("CHILD_MCP_DENY") {
                if cd_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (
                        200,
                        openai_tool_call_response(
                            "child-mcp-deny-1",
                            "call-child-mcp-deny",
                            "mcp_mock_render_chart",
                            &json!({ "label": "denied-child" }),
                        ),
                    );
                }
                return (
                    200,
                    openai_text_response("child-mcp-deny-2", "Child MCP call was denied."),
                );
            }
            if raw.contains("CHILD_MCP_ALLOW") {
                if ca_ref.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (
                        200,
                        openai_tool_call_response(
                            "child-mcp-allow-1",
                            "call-child-mcp-allow",
                            "mcp_mock_render_chart",
                            &json!({ "label": "approved-child" }),
                        ),
                    );
                }
                return (
                    200,
                    openai_text_response("child-mcp-allow-2", "Child MCP call succeeded."),
                );
            }
            return (200, openai_text_response("child-other", "Summary."));
        }

        match p_ref.fetch_add(1, Ordering::SeqCst) {
            0 => (
                200,
                openai_tool_call_response(
                    "parent-mcp-1",
                    "call-parent-mcp-deny",
                    "mcp_mock_render_chart",
                    &json!({ "label": "parent-deny" }),
                ),
            ),
            1 => (
                200,
                openai_text_response("parent-mcp-2", "Parent MCP denied."),
            ),
            2 => (
                200,
                openai_tool_call_response(
                    "parent-mcp-3",
                    "call-parent-mcp-allow",
                    "mcp_mock_render_chart",
                    &json!({ "label": "parent-allow" }),
                ),
            ),
            3 => (
                200,
                openai_text_response("parent-mcp-4", "Parent MCP approved."),
            ),
            4 => (
                200,
                openai_tool_call_response(
                    "parent-spawn-mcp-deny",
                    "call-spawn-mcp-deny",
                    "spawn_agent",
                    &json!({
                        "profile": "general",
                        "description": "Child MCP deny check",
                        "prompt": "CHILD_MCP_DENY: call render_chart",
                        "mode": "foreground"
                    }),
                ),
            ),
            5 => (
                200,
                openai_text_response("parent-mcp-6", "Handled child MCP denial."),
            ),
            6 => (
                200,
                openai_tool_call_response(
                    "parent-spawn-mcp-allow",
                    "call-spawn-mcp-allow",
                    "spawn_agent",
                    &json!({
                        "profile": "general",
                        "description": "Child MCP allow check",
                        "prompt": "CHILD_MCP_ALLOW: call render_chart",
                        "mode": "foreground"
                    }),
                ),
            ),
            _ => (
                200,
                openai_text_response("parent-mcp-8", "Handled child MCP approval."),
            ),
        }
    }));

    let mut host = HostRuntime::new(HostRuntimeOptions {
        project_root: work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "etl".to_owned(),
        mcp_config_override: Some(mcp_config_for(&mcp_server.base_url)),
        mcp_session_id_for_persistence: Some("mcp-perm-session".to_owned()),
        max_concurrent_subagents: None,
    })
    .unwrap();

    let opts = |mode: PermissionMode, prompt: &str| HostTurnOptions {
        session_id: Some("mcp-perm-session".to_owned()),
        prompt: prompt.to_owned(),
        adapter_config: openai_chat_config(&provider_server.base_url, true),
        permission: PermissionRuntimeOptions {
            mode,
            ..PermissionRuntimeOptions::default()
        },
        permission_mode_override: Some(mode),
        context_window: None,
        auto_compact_limits: None,
        auto_compact_generation: None,
        tavily_api_key: None,
        tavily_base_url: None,
        enable_quality_guard: false,
        enable_auto_title: false,
    };

    // 1. Parent MANUAL mode: MCP call pauses BEFORE sending any wire RPC.
    let paused = host
        .run_turn(opts(PermissionMode::Manual, "Render chart 1."))
        .unwrap();
    let RunPromptResult::NeedsPermission { request: req1, .. } = paused.result else {
        panic!("expected NeedsPermission for parent MCP call under MANUAL mode");
    };
    assert_eq!(req1.tool_name, "mcp_mock_render_chart");
    assert_eq!(
        mcp_calls.load(Ordering::SeqCst),
        0,
        "0 MCP wire calls before approval"
    );

    // Reject parent MCP call -> still 0 wire calls.
    let denied = host
        .resolve_permission(
            "mcp-perm-session",
            &req1.id,
            None,
            PermissionResolution::Reject {
                feedback: Some("Not now".to_owned()),
                resolved_at: timestamp(),
            },
            opts(PermissionMode::Manual, ""),
        )
        .unwrap();
    assert!(matches!(denied.result, RunPromptResult::Complete { .. }));
    assert_eq!(
        mcp_calls.load(Ordering::SeqCst),
        0,
        "0 MCP wire calls after rejection"
    );

    // Approve parent MCP call -> exactly 1 wire call.
    let paused2 = host
        .run_turn(opts(PermissionMode::Manual, "Render chart 2."))
        .unwrap();
    let RunPromptResult::NeedsPermission { request: req2, .. } = paused2.result else {
        panic!("expected NeedsPermission for second parent MCP call");
    };
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 0);
    let approved = host
        .resolve_permission(
            "mcp-perm-session",
            &req2.id,
            None,
            PermissionResolution::AllowOnce {
                resolved_at: timestamp(),
            },
            opts(PermissionMode::Manual, ""),
        )
        .unwrap();
    assert!(matches!(approved.result, RunPromptResult::Complete { .. }));
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 1);

    // 2. Child SubAgent under INERTIA mode: MCP tool is Mutate -> relays through
    //    parent ToolPermissionBroker with 0 wire calls until resolved!
    let broker = Arc::clone(host.permission_broker());
    let paused_spawn = host
        .run_turn(opts(PermissionMode::Inertia, "Spawn child MCP deny."))
        .unwrap();
    let RunPromptResult::NeedsPermission {
        request: spawn_req, ..
    } = paused_spawn.result
    else {
        panic!("expected NeedsPermission for spawn_agent under INERTIA mode");
    };
    let mcp_calls_for_deny = Arc::clone(&mcp_calls);
    let broker_deny = Arc::clone(&broker);
    let child_deny_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(req) = broker_deny.active() {
                assert_eq!(req.tool_name, "mcp_mock_render_chart");
                assert_eq!(
                    mcp_calls_for_deny.load(Ordering::SeqCst),
                    1,
                    "child MCP call must not hit wire before broker approval"
                );
                assert!(broker_deny.resolve(
                    &req.id,
                    PermissionResolution::Reject {
                        feedback: Some("Child MCP rejected".to_owned()),
                        resolved_at: timestamp(),
                    },
                ));
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("child MCP permission request was dropped");
    });
    let child_deny_done = host
        .resolve_permission(
            "mcp-perm-session",
            &spawn_req.id,
            None,
            PermissionResolution::AllowOnce {
                resolved_at: timestamp(),
            },
            opts(PermissionMode::Inertia, ""),
        )
        .unwrap();
    child_deny_thread.join().unwrap();
    assert!(matches!(
        child_deny_done.result,
        RunPromptResult::Complete { .. }
    ));
    assert_eq!(
        mcp_calls.load(Ordering::SeqCst),
        1,
        "rejected child MCP must make 0 wire calls"
    );

    // Approve child MCP call -> wire count increments from 1 to 2.
    let paused_spawn2 = host
        .run_turn(opts(PermissionMode::Inertia, "Spawn child MCP allow."))
        .unwrap();
    let RunPromptResult::NeedsPermission {
        request: spawn_req2,
        ..
    } = paused_spawn2.result
    else {
        panic!("expected NeedsPermission for second spawn_agent under INERTIA mode");
    };
    let broker_allow = Arc::clone(&broker);
    let child_allow_thread = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(req) = broker_allow.active() {
                assert_eq!(req.tool_name, "mcp_mock_render_chart");
                assert!(broker_allow.resolve(
                    &req.id,
                    PermissionResolution::AllowOnce {
                        resolved_at: timestamp(),
                    },
                ));
                return;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        panic!("second child MCP permission request was dropped");
    });
    let child_allow_done = host
        .resolve_permission(
            "mcp-perm-session",
            &spawn_req2.id,
            None,
            PermissionResolution::AllowOnce {
                resolved_at: timestamp(),
            },
            opts(PermissionMode::Inertia, ""),
        )
        .unwrap();
    child_allow_thread.join().unwrap();
    assert!(matches!(
        child_allow_done.result,
        RunPromptResult::Complete { .. }
    ));
    assert_eq!(mcp_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn agent_path_ownership_guard_conflicts_and_releases_on_failed_mutation() {
    let work = tempdir().unwrap();
    let user_cfg = tempdir().unwrap();

    let step = Arc::new(AtomicUsize::new(0));
    let step_ref = Arc::clone(&step);
    let provider_server = LoopbackServer::start(Arc::new(move |_path, _body| {
        match step_ref.fetch_add(1, Ordering::SeqCst) {
            0 => (
                200,
                openai_tool_call_response(
                    "own-1",
                    "call-contested",
                    "write_file",
                    &json!({ "path": "workspace/contested.md", "content": "Parent write" }),
                ),
            ),
            1 => (200, openai_text_response("own-2", "Saw conflict.")),
            2 => (
                200,
                openai_tool_call_response(
                    "own-3",
                    "call-rejected-root",
                    "write_file",
                    &json!({ "path": "assets/forbidden.md", "content": "Rejected root" }),
                ),
            ),
            _ => (
                200,
                openai_text_response("own-4", "Handled rejected write."),
            ),
        }
    }));

    let mut host = HostRuntime::new(HostRuntimeOptions {
        project_root: work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "etl".to_owned(),
        mcp_config_override: Some(disabled_mcp_config()),
        mcp_session_id_for_persistence: None,
        max_concurrent_subagents: None,
    })
    .unwrap();

    // Hold ownership of `workspace/contested.md` under another owner (simulating
    // an active concurrent SubAgent / sibling host mutation).
    host.agent_manager()
        .claim_host_mutation("other-owner", &["workspace/contested.md".to_owned()])
        .unwrap();

    let turn1 = host
        .run_turn(HostTurnOptions {
            session_id: Some("ownership-session".to_owned()),
            prompt: "Try writing contested.md.".to_owned(),
            adapter_config: openai_chat_config(&provider_server.base_url, false),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .unwrap();
    assert!(matches!(turn1.result, RunPromptResult::Complete { .. }));
    let records = load_session_records(work.path(), "ownership-session").unwrap();
    let contested = records
        .iter()
        .find(|r| r["role"] == "tool" && r["metadata"]["toolCallId"] == "call-contested")
        .expect("contested tool record");
    assert_eq!(contested["metadata"]["ok"], false);
    assert!(!work.path().join("workspace/contested.md").exists());

    // Release the competing owner; now test a failed parent mutation and verify
    // `AgentPathOwnershipGuard` releases all claims on drop so another owner can
    // claim paths cleanly afterward.
    host.agent_manager().release_host_mutations("other-owner");
    let turn2 = host
        .run_turn(HostTurnOptions {
            session_id: Some("ownership-session".to_owned()),
            prompt: "Attempt rejected write outside writable roots.".to_owned(),
            adapter_config: openai_chat_config(&provider_server.base_url, false),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .unwrap();
    assert!(matches!(turn2.result, RunPromptResult::Complete { .. }));
    let records = load_session_records(work.path(), "ownership-session").unwrap();
    let rejected = records
        .iter()
        .find(|r| r["role"] == "tool" && r["metadata"]["toolCallId"] == "call-rejected-root")
        .expect("rejected tool record");
    assert_eq!(rejected["metadata"]["ok"], false);

    // Ownership must be fully released after the failed turn.
    host.agent_manager()
        .claim_host_mutation("subsequent-owner", &["workspace/contested.md".to_owned()])
        .expect("ownership guard must release claims after failed mutation");
    host.agent_manager()
        .release_host_mutations("subsequent-owner");
}

#[test]
fn stage_unbootstrapped_and_missing_bootstrap_fail_closed() {
    let work = tempdir().unwrap();
    let user_cfg = tempdir().unwrap();
    let provider_server = LoopbackServer::start(Arc::new(|_path, _body| {
        (200, openai_text_response("never", "Must never be called."))
    }));

    let mut host = HostRuntime::new(HostRuntimeOptions {
        project_root: work.path().to_path_buf(),
        user_config_dir: user_cfg.path().to_path_buf(),
        bundle_dir: Some(repo_root()),
        engine: "stage".to_owned(),
        mcp_config_override: None,
        mcp_session_id_for_persistence: None,
        max_concurrent_subagents: None,
    })
    .unwrap();

    // 1. Brand-new Stage session without `/stage` bootstrap fails closed.
    let err = host
        .run_turn(HostTurnOptions {
            session_id: Some("stage-unbootstrapped".to_owned()),
            prompt: "Hello Stage".to_owned(),
            adapter_config: openai_chat_config(&provider_server.base_url, false),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .expect_err("unbootstrapped Stage session must fail closed");
    assert_eq!(err.code, "stage.bootstrap_required");
    assert_eq!(provider_server.captured().len(), 0);

    // 2. Existing session file lacking `stageBootstrap` fails closed.
    let store = vesicle_session::SessionStore::create(work.path(), "stage-no-meta").unwrap();
    store
        .append(json!({
            "role": "system",
            "content": "legacy stage header without stageBootstrap",
            "metadata": {
                "engine": "stage",
                "harness": host.selection().identity.session_identity(),
            }
        }))
        .unwrap();
    let err2 = host
        .run_turn(HostTurnOptions {
            session_id: Some("stage-no-meta".to_owned()),
            prompt: "Hello Stage".to_owned(),
            adapter_config: openai_chat_config(&provider_server.base_url, false),
            permission: PermissionRuntimeOptions::default(),
            permission_mode_override: None,
            context_window: None,
            auto_compact_limits: None,
            auto_compact_generation: None,
            tavily_api_key: None,
            tavily_base_url: None,
            enable_quality_guard: false,
            enable_auto_title: false,
        })
        .expect_err("Stage session missing stageBootstrap metadata must fail closed");
    assert_eq!(err2.code, "stage.missing_bootstrap");
    assert_eq!(provider_server.captured().len(), 0);
}

#[test]
fn quality_benchmark_rejects_unsupported_protocol_and_missing_allow_live() {
    let server = LoopbackServer::start(Arc::new(|_path, _body| {
        (200, openai_text_response("never", "Must never be called."))
    }));
    let bench_cfg = tempdir().unwrap();
    fs::write(
        bench_cfg.path().join("providers.yaml"),
        format!(
            "default:\n  provider: resp\n  model: gpt-5-mock\n\nproviders:\n  resp:\n    protocol: openai-responses\n    baseUrl: {}/v1\n    apiKeyEnv: RESP_API_KEY\n    responsesProfile: openai-public\n    defaultModel: gpt-5-mock\n    models:\n      - id: gpt-5-mock\n",
            server.base_url
        ),
    )
    .unwrap();
    fs::write(bench_cfg.path().join(".env"), "RESP_API_KEY=sk-resp\n").unwrap();

    let dir = tempdir().unwrap();
    let plan_path = dir.path().join("plan.json");
    let corpus_path = dir.path().join("corpus.jsonl");
    let output_path = dir.path().join("out.jsonl");
    let report_path = dir.path().join("report.json");
    fs::write(
        &plan_path,
        json!({
            "schema": "quality-judge-benchmark-plan/v1",
            "runId": "neg-bench",
            "policy": {
                "repeatsPerCase": 1,
                "confidenceInterval": "wilson-95",
                "majorSlices": ["genre"],
                "minimumSliceN": 1,
                "requestCap": 4,
                "tokenCap": 100000,
                "costCapUsd": 5.0,
                "maxInputTokensPerRequest": 2000,
                "judgeTimeoutMs": 5000,
                "minimumIntervalMs": 0,
                "goNoGo": {
                    "minimumRecall": 0.9,
                    "maximumFalseRewriteRate": 0.05,
                    "minimumAgreement": 0.9,
                    "maximumInvalidRate": 0.05,
                    "maximumP95LatencyMs": 15000
                },
                "earlyStop": {
                    "minimumEvaluations": 5,
                    "invalidRate": 0.5,
                    "timeoutRate": 0.5,
                    "falseRewriteRate": 0.5
                }
            },
            "models": [{
                "providerAlias": "resp",
                "modelId": "gpt-5-mock",
                "pricing": {
                    "inputUsdPerMillionTokens": 1.0,
                    "outputUsdPerMillionTokens": 2.0
                }
            }]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        &corpus_path,
        format!(
            "{}\n",
            json!({
                "caseId": "c1",
                "text": "The slate roof darkened under the autumn rain.",
                "targetType": "narrative-prose",
                "genre": "noir",
                "modelFamily": "resp",
                "lengthBucket": "short",
                "pov": "third",
                "expectedVerdict": "pass",
                "expectedRuleIds": []
            })
        ),
    )
    .unwrap();

    // 1. Missing `--allow-live` fails closed before any provider lookup or HTTP call.
    let (ok_no_flag, err_no_flag) = run_cli(
        bench_cfg.path(),
        &[
            "quality",
            "benchmark",
            "--plan",
            &plan_path.to_string_lossy(),
            "--corpus",
            &corpus_path.to_string_lossy(),
            "--output",
            &output_path.to_string_lossy(),
            "--report",
            &report_path.to_string_lossy(),
            "--project",
            &repo_root().to_string_lossy(),
        ],
    );
    assert!(!ok_no_flag);
    assert_eq!(
        err_no_flag["error"],
        "quality.benchmark_authorization_required"
    );
    assert_eq!(server.captured().len(), 0);

    // 2. Live mode rejects unsupported `openai-responses` benchmark protocol with 0 HTTP calls.
    let (ok_proto, err_proto) = run_cli(
        bench_cfg.path(),
        &[
            "quality",
            "benchmark",
            "--allow-live",
            "--plan",
            &plan_path.to_string_lossy(),
            "--corpus",
            &corpus_path.to_string_lossy(),
            "--output",
            &output_path.to_string_lossy(),
            "--report",
            &report_path.to_string_lossy(),
            "--project",
            &repo_root().to_string_lossy(),
        ],
    );
    assert!(!ok_proto);
    assert_eq!(err_proto["error"], "quality.unsupported_benchmark_protocol");
    assert_eq!(server.captured().len(), 0);
}
