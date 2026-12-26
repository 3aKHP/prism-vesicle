//! End-to-end S4 integration tests wiring `TuiApp` + REAL `RealHostBridge`
//! (`HostRuntime`) + deterministic loopback OpenAI-compatible mock server, plus
//! CLI locale & machine-output preservation tests.

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};
use serde_json::{Value, json};
use tempfile::TempDir;
use vesicle_cli::tui_cmd::{RealHostBridge, RealHostBridgeOptions};
use vesicle_i18n::Locale;
use vesicle_setup::{SetupConfiguration, SetupPermissionChoice, write_setup_configuration};
use vesicle_subagents::{
    AgentExecutionMode, AgentMetadata, AgentSpec, AgentStatus, AgentStore,
    terminal_result_from_metadata,
};
use vesicle_tui::{
    app::{TuiApp, TuiAppConfig, TuiHostBridge},
    panels::{BottomSurfaceKind, ShellPage},
    workspace::{ViewMode, WorkspaceFocusRegion},
    workspace_ops::{ValidationVerdict, move_entry},
};

const VALID_CHARACTER_CARD: &str = "\
---
name: Mira
archetype: voyager
age_gender: \"30\"
inventory: compass
---
## Visual Cortex
Clear gaze and weathered coat.
## Biography
Born by the harbor.
## Cognitive Stack
Analytical under pressure.
## Instinct Protocol
Checks exits first.
## Persona Topology
### Invariant Axes
- Loyal to crew
- Refuses reckless bets
### Variant Axes
- Softens toward trust under sustained kindness
- Tightens control during storms
- Opens up around old charts
### Boundary Conditions
- Hard limit: never abandons a stranded traveler
## Narrative Engine
Drives toward the uncharted reef.
## World Context
Coastal archipelago in late autumn.
";

fn repo_bundle_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn press(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new_with_kind(
        code,
        modifiers,
        KeyEventKind::Press,
    ))
}

fn render_text(app: &mut TuiApp, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    terminal
        .draw(|frame| {
            app.render(frame.area(), frame.buffer_mut());
        })
        .expect("draw frame");
    buffer_to_string(terminal.backend().buffer())
}

fn buffer_to_string(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = Vec::with_capacity(usize::from(area.height));
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        for x in area.x..area.x + area.width {
            row.push_str(buf[(x, y)].symbol());
        }
        out.push(row);
    }
    out.join("\n")
}

fn wait_until_idle(app: &mut TuiApp, bridge: &mut RealHostBridge) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while app.is_busy() && Instant::now() < deadline {
        app.tick(50, bridge);
        thread::sleep(Duration::from_millis(15));
    }
    // Drain any final trailing event.
    app.tick(20, bridge);
    assert!(!app.is_busy(), "timed out waiting for HostRuntime turn");
}

#[derive(Clone, Debug)]
struct RecordedRequest {
    body: Value,
}

#[derive(Clone)]
enum MockReply {
    Text(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
}

struct LoopbackMockServer {
    port: u16,
    stop: Arc<AtomicBool>,
    recorded: Arc<Mutex<Vec<RecordedRequest>>>,
    script: Arc<Mutex<Vec<MockReply>>>,
    join: Option<thread::JoinHandle<()>>,
}

impl LoopbackMockServer {
    fn start(replies: Vec<MockReply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("set nonblocking");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(replies));

        let stop_bg = Arc::clone(&stop);
        let recorded_bg = Arc::clone(&recorded);
        let script_bg = Arc::clone(&script);

        let join = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let raw = read_http_request(&mut stream);
                        let body_json: Value = raw
                            .split_once("\r\n\r\n")
                            .and_then(|(_, b)| serde_json::from_str(b).ok())
                            .unwrap_or(Value::Null);
                        let streaming = body_json["stream"].as_bool().unwrap_or(false);
                        let is_side = body_json["messages"].as_array().is_some_and(|msgs| {
                            msgs.iter().any(|m| {
                                m["content"]
                                    .as_str()
                                    .is_some_and(|c| c.contains("<side_question>"))
                            })
                        });
                        let is_title = body_json["messages"].as_array().is_some_and(|msgs| {
                            msgs.iter().any(|m| {
                                m["content"]
                                    .as_str()
                                    .is_some_and(|c| c.contains("short session title"))
                            })
                        });
                        let is_compact = body_json["messages"].as_array().is_some_and(|msgs| {
                            msgs.iter().any(|m| {
                                m["content"]
                                    .as_str()
                                    .is_some_and(|c| c.contains("Summarize the conversation"))
                            })
                        });

                        recorded_bg.lock().unwrap_or_else(|e| e.into_inner()).push(
                            RecordedRequest {
                                body: body_json.clone(),
                            },
                        );

                        let reply = if is_side {
                            MockReply::Text(
                                "Side explanation: Mira is a harbor voyager card.".to_owned(),
                            )
                        } else if is_title {
                            MockReply::Text("Hero Card Session".to_owned())
                        } else if is_compact {
                            MockReply::Text(
                                "Compacted summary: hero card drafted and approved.".to_owned(),
                            )
                        } else {
                            let mut q = script_bg.lock().unwrap_or_else(|e| e.into_inner());
                            if q.is_empty() {
                                MockReply::Text("Fallback assistant reply.".to_owned())
                            } else {
                                q.remove(0)
                            }
                        };

                        write_mock_http_reply(&mut stream, &reply, streaming);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            stop,
            recorded,
            script,
            join: Some(join),
        }
    }

    fn push_reply(&self, reply: MockReply) {
        self.script
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(reply);
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Drop for LoopbackMockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    let mut data = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut expected_len: Option<usize> = None;
    let mut header_end: Option<usize> = None;

    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
        if header_end.is_none()
            && let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let headers = String::from_utf8_lossy(&data[..pos]);
            for line in headers.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    expected_len = v.trim().parse::<usize>().ok();
                }
            }
        }
        if let (Some(h_end), Some(c_len)) = (header_end, expected_len)
            && data.len() >= h_end + c_len
        {
            break;
        }
        if header_end.is_some() && expected_len.is_none() {
            break;
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

fn write_mock_http_reply(stream: &mut std::net::TcpStream, reply: &MockReply, streaming: bool) {
    if streaming {
        let body = match reply {
            MockReply::Text(text) => {
                let c1 = json!({
                    "id": "chatcmpl-s4",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": Value::Null}]
                });
                let c2 = json!({
                    "id": "chatcmpl-s4",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 120, "completion_tokens": 40, "total_tokens": 160}
                });
                format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
            }
            MockReply::ToolCall {
                id,
                name,
                arguments,
            } => {
                let c1 = json!({
                    "id": "chatcmpl-s4-tc",
                    "choices": [{
                        "index": 0,
                        "delta": {
                            "role": "assistant",
                            "tool_calls": [{
                                "index": 0,
                                "id": id,
                                "type": "function",
                                "function": {"name": name, "arguments": arguments}
                            }]
                        },
                        "finish_reason": Value::Null
                    }]
                });
                let c2 = json!({
                    "id": "chatcmpl-s4-tc",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
                });
                format!("data: {c1}\n\ndata: {c2}\n\ndata: [DONE]\n\n")
            }
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    } else {
        let json_body = match reply {
            MockReply::Text(text) => json!({
                "id": "chatcmpl-s4",
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": text}
                }],
                "usage": {"prompt_tokens": 100, "completion_tokens": 30, "total_tokens": 130}
            }),
            MockReply::ToolCall {
                id,
                name,
                arguments,
            } => json!({
                "id": "chatcmpl-s4-tc",
                "choices": [{
                    "index": 0,
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": id,
                            "type": "function",
                            "function": {"name": name, "arguments": arguments}
                        }]
                    }
                }]
            }),
        }
        .to_string();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            json_body.len(),
            json_body
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}

#[test]
fn full_s4_workflow_chain_with_real_host_runtime_and_loopback_provider() {
    let project_dir = TempDir::new().expect("project tempdir");
    let config_dir = TempDir::new().expect("config tempdir");
    let bundle_dir = repo_bundle_dir();

    // 1. Start deterministic loopback OpenAI-compatible provider scripting:
    //    (a) ETL turn 1 -> request_confirmation stop gate (`blueprint-confirmation`)
    //    (b) After gate approval -> write_file(`workspace/characters/hero.md`)
    //    (c) Final ETL assistant confirmation
    let write_args = json!({
        "path": "workspace/characters/hero.md",
        "content": VALID_CHARACTER_CARD
    })
    .to_string();
    let gate_args = json!({
        "gate": "blueprint-confirmation",
        "summary": "Approve drafting Mira's character card under workspace/characters/hero.md?"
    })
    .to_string();

    let server = LoopbackMockServer::start(vec![
        MockReply::ToolCall {
            id: "call_gate_1".to_owned(),
            name: "request_confirmation".to_owned(),
            arguments: gate_args,
        },
        MockReply::ToolCall {
            id: "call_write_1".to_owned(),
            name: "write_file".to_owned(),
            arguments: write_args,
        },
        MockReply::Text("Drafted workspace/characters/hero.md cleanly.".to_owned()),
    ]);

    // Provision clean host configuration via REAL transactional `vesicle-setup` writer.
    let cfg_path = config_dir.path().to_path_buf();
    let env_lookup = |key: &str| -> Option<String> {
        if key == "VESICLE_CONFIG_DIR" {
            Some(cfg_path.to_string_lossy().into_owned())
        } else {
            None
        }
    };
    let setup_result = write_setup_configuration(
        &SetupConfiguration {
            provider_preset: None,
            base_url: format!("http://localhost:{}/v1", server.port),
            api_key: "sk-s4-loopback-key".to_owned(),
            model_ids: vec!["s4-mock-model".to_owned()],
            default_model: "s4-mock-model".to_owned(),
            tavily_api_key: None,
            mcp_servers: Vec::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: Some(project_dir.path().to_string_lossy().into_owned()),
        },
        &env_lookup,
    )
    .expect("transactional setup write succeeds");
    assert!(setup_result.provider_path.is_file());
    assert!(setup_result.env_path.is_file());

    // 2. Boot REAL `RealHostBridge` + `TuiApp` on `etl` engine.
    let mut bridge = RealHostBridge::new(RealHostBridgeOptions {
        project_root: project_dir.path().to_path_buf(),
        user_config_dir: Some(cfg_path.clone()),
        bundle_dir: Some(bundle_dir.clone()),
        engine: "etl".to_owned(),
        provider_override: None,
        model_override: None,
        resume_session_id: None,
        dangerously_skip_permissions: false,
        locale: Locale::En,
    })
    .expect("initialize RealHostBridge");

    let mut app = TuiApp::new(
        TuiAppConfig::default(),
        bridge.initial_snapshot().expect("initial snapshot"),
        None,
    );
    assert_eq!(app.header.engine_id, "etl");
    assert!(app.footer.has_api_key);

    // Submit prompt -> hits `request_confirmation` stop gate.
    app.composer.set_value(
        "Create character card for Mira",
        "Create character card for Mira".len(),
    );
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    wait_until_idle(&mut app, &mut bridge);

    assert_eq!(
        app.bottom_surface.resolve_for_page(app.page).kind(),
        BottomSurfaceKind::Gate,
        "expected ETL stop gate mounted in BottomSurface"
    );

    // Test Ctrl+O to Workspace while gate is pending: 1-line strip visible & Enter blocked!
    app.handle_event(
        press(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert_eq!(app.page, ShellPage::Workspace);
    let ws_frame = render_text(&mut app, 100, 30);
    assert!(ws_frame.contains("Ctrl+O"));
    app.workspace
        .set_focus_region(WorkspaceFocusRegion::Composer);
    app.composer.set_value("blocked draft", 13);
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    assert_eq!(app.composer.value, "blocked draft");
    app.composer.clear();

    // Ctrl+O back to Chat -> approve gate -> guarded `write_file` writes hero.md -> turn completes!
    app.handle_event(
        press(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert_eq!(app.page, ShellPage::Chat);
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    wait_until_idle(&mut app, &mut bridge);

    let hero_path = project_dir.path().join("workspace/characters/hero.md");
    assert!(
        hero_path.is_file(),
        "guarded write_file must create workspace/characters/hero.md"
    );
    let session_id = app
        .session_id
        .clone()
        .expect("ETL turn must persist a durable session id");

    // 3. Switch to Workspace -> open hero.md -> edit via B3 -> save -> B4 character-card validation -> rename & rekey!
    app.execute_slash_command("/workspace workspace/characters/hero.md", &mut bridge);
    assert_eq!(app.page, ShellPage::Workspace);
    assert_eq!(
        app.validation
            .snapshot_for("workspace/characters/hero.md")
            .expect("auto-validated on open")
            .verdict,
        ValidationVerdict::Passed
    );

    app.workspace.toggle_view_mode();
    assert_eq!(app.workspace.view_mode(), ViewMode::Source);
    app.workspace
        .buffers
        .active_buffer_mut()
        .unwrap()
        .goto_line(15);
    app.handle_event(press(KeyCode::Char(' '), KeyModifiers::NONE), &mut bridge);
    assert!(
        app.validation
            .snapshot_for("workspace/characters/hero.md")
            .unwrap()
            .stale
    );
    app.handle_event(
        press(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    assert!(
        !app.validation
            .snapshot_for("workspace/characters/hero.md")
            .unwrap()
            .stale
    );

    let moved = move_entry(
        project_dir.path(),
        "workspace/characters/hero.md",
        "workspace/characters/mira.md",
        false,
    )
    .expect("B4 rename");
    app.apply_workspace_file_op(&moved);
    assert_eq!(
        app.workspace.buffers.active_path(),
        Some("workspace/characters/mira.md")
    );
    assert!(
        app.validation
            .snapshot_for("workspace/characters/mira.md")
            .is_some()
    );

    // Return to Chat, rename session title durably, and exercise /btw isolated side question!
    app.handle_event(
        press(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    app.execute_slash_command("/title rename Mira Character Session", &mut bridge);
    assert_eq!(app.session_title.as_deref(), Some("Mira Character Session"));

    // /btw reaches loopback server with ZERO tools and does not mutate session JSONL.
    let session_file = project_dir
        .path()
        .join(format!(".vesicle/sessions/{session_id}.jsonl"));
    let jsonl_before_btw = fs::read_to_string(&session_file).unwrap();
    app.execute_slash_command("/btw who is Mira?", &mut bridge);
    let btw_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < btw_deadline {
        app.tick(25, &mut bridge);
        if app
            .side_question
            .current_exchange()
            .is_some_and(|e| e.phase == vesicle_tui::side_question::SideQuestionPhase::Complete)
        {
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let exchange = app
        .side_question
        .current_exchange()
        .expect("side question exchange present");
    assert!(exchange.answer.contains("harbor voyager"));
    assert_eq!(
        fs::read_to_string(&session_file).unwrap(),
        jsonl_before_btw,
        "/btw must never mutate durable session JSONL"
    );
    // Verify the `/btw` HTTP request carried zero tools.
    assert!(
        server.recorded().iter().any(|req| {
            req.body["messages"].as_array().is_some_and(|m| {
                m.iter().any(|x| {
                    x["content"]
                        .as_str()
                        .is_some_and(|c| c.contains("<side_question>"))
                })
            }) && req
                .body
                .get("tools")
                .is_none_or(|t| t.as_array().is_some_and(Vec::is_empty))
        }),
        "/btw request must be strictly tool-free"
    );
    app.handle_event(press(KeyCode::Esc, KeyModifiers::NONE), &mut bridge);

    // 4. Exercise Ctrl+R regeneration -> /branch candidate tree -> /branch switch -> /rewind -> /compact!
    server.push_reply(MockReply::Text(
        "Regenerated candidate reply v2.".to_owned(),
    ));
    app.handle_event(
        press(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &mut bridge,
    );
    wait_until_idle(&mut app, &mut bridge);

    let forks = bridge
        .list_branch_tree()
        .expect("branch tree after regenerate");
    assert!(
        !forks.is_empty(),
        "expected candidate branch fork after Ctrl+R"
    );
    let inactive_leaf = forks[0]
        .candidates
        .iter()
        .find(|c| !c.active_path)
        .map(|c| c.endpoint_uuid.clone())
        .expect("expected inactive candidate branch to switch to");
    let _ = bridge
        .preview_branch_switch(&inactive_leaf)
        .expect("read-only branch switch preview");
    let switched_snap = bridge
        .switch_branch(&inactive_leaf)
        .expect("switch active branch");
    app.apply_snapshot(switched_snap);

    // /rewind conversation to first authored prompt
    let (points, _) = bridge.list_rewind_points().expect("list rewind points");
    assert!(!points.is_empty());
    let (rewound_snap, _) = bridge
        .rewind(
            &points[0].uuid,
            vesicle_tui::panels::RewindRestoreOption::Conversation,
            None,
        )
        .expect("rewind conversation");
    app.apply_snapshot(rewound_snap);

    // Run one more turn and test /compact!
    server.push_reply(MockReply::Text("Post-rewind response.".to_owned()));
    app.composer.set_value("Continue story", 14);
    app.handle_event(press(KeyCode::Enter, KeyModifiers::NONE), &mut bridge);
    wait_until_idle(&mut app, &mut bridge);

    app.execute_slash_command("/compact keep Mira details", &mut bridge);

    // 5. Switch to `runtime` engine -> verify `/skill` catalog + activation & SubAgent idle delivery!
    app.execute_slash_command("/engine runtime", &mut bridge);
    assert_eq!(app.header.engine_id, "runtime");

    let skills = bridge
        .list_skills()
        .expect("list eligible skills on runtime");
    assert!(
        skills.iter().any(|s| s.name == "vesicle-docs"),
        "expected bundled first-party vesicle-docs skill in catalog, got: {skills:?}"
    );
    app.execute_slash_command("/skill vesicle-docs --context-only", &mut bridge);
    assert!(
        app.sidebar
            .active_skills
            .iter()
            .any(|s| s == "vesicle-docs")
    );

    // Seed a completed background SubAgent inbox entry for the active session and verify idle delivery.
    let runtime_sid = app.session_id.clone().expect("runtime session id");
    let store = AgentStore::new(project_dir.path());
    let meta = AgentMetadata {
        spec: AgentSpec {
            profile_id: "researcher".to_owned(),
            description: "Check lore consistency".to_owned(),
            prompt: "Inspect notes".to_owned(),
            mode: AgentExecutionMode::Background,
            parent_session_id: runtime_sid.clone(),
            parent_tool_call_id: "call_agent_1".to_owned(),
            delegation: None,
            delegation_failure: None,
        },
        run_id: "run_bg_1".to_owned(),
        handle: "researcher#1".to_owned(),
        status: AgentStatus::Completed,
        created_at: "2026-01-01T00:00:00Z".to_owned(),
        updated_at: "2026-01-01T00:00:01Z".to_owned(),
        child_session_id: None,
        result: Some("All lore checks passed.".to_owned()),
        error: None,
        usage: None,
        tool_uses: None,
        recovery_complete: None,
        attempts: None,
        error_category: None,
    };
    store.save(&meta).expect("save subagent metadata");
    let terminal_result = terminal_result_from_metadata(&meta).expect("terminal result");
    store
        .enqueue(&meta, &terminal_result)
        .expect("enqueue completed subagent");
    // Idle tick drains background SubAgents into parent session automatically!
    app.tick(800, &mut bridge);
    assert!(
        app.transcript.iter().any(|item| matches!(
            &item.body,
            vesicle_tui::transcript::TranscriptBody::System { text, .. } if text.contains("SubAgent")
        )),
        "idle tick should deliver background SubAgent completion"
    );

    // 6. Drop & recreate `TuiApp` + `RealHostBridge` -> `/resume` recovers durable session + title!
    drop(app);
    drop(bridge);

    let mut bridge2 = RealHostBridge::new(RealHostBridgeOptions {
        project_root: project_dir.path().to_path_buf(),
        user_config_dir: Some(cfg_path),
        bundle_dir: Some(bundle_dir),
        engine: "etl".to_owned(),
        provider_override: None,
        model_override: None,
        resume_session_id: None,
        dangerously_skip_permissions: false,
        locale: Locale::En,
    })
    .expect("recreate RealHostBridge");
    let mut app2 = TuiApp::new(
        TuiAppConfig::default(),
        bridge2.initial_snapshot().unwrap(),
        None,
    );
    app2.execute_slash_command(&format!("/resume {session_id}"), &mut bridge2);
    assert_eq!(app2.session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(
        app2.session_title.as_deref(),
        Some("Mira Character Session")
    );
    assert!(
        !app2.transcript.is_empty(),
        "resumed session must restore durable transcript"
    );
}

#[test]
fn cli_locale_switches_help_while_preserving_machine_json_outputs() {
    let bin = env!("CARGO_BIN_EXE_vesicle-rust-dev");

    // 1. VESICLE_LANG=zh-CN produces localized Chinese help.
    let zh_env = Command::new(bin)
        .arg("--help")
        .env("VESICLE_LANG", "zh-CN")
        .output()
        .expect("run --help with VESICLE_LANG=zh-CN");
    assert!(zh_env.status.success());
    let zh_stdout = String::from_utf8(zh_env.stdout).unwrap();
    assert!(zh_stdout.contains("用法:"));
    assert!(zh_stdout.contains("vesicle-rust-dev tui"));
    assert!(zh_stdout.contains("vesicle-rust-dev setup"));

    // 2. Explicit --lang zh-CN works on top-level, `tui --help`, and `setup --help`.
    for args in [
        vec!["--lang", "zh-CN", "--help"],
        vec!["tui", "--lang", "zh-CN", "--help"],
        vec!["setup", "--lang", "zh-CN", "--help"],
    ] {
        let out = Command::new(bin)
            .args(&args)
            .env("VESICLE_LANG", "en")
            .output()
            .expect("run localized help");
        assert!(out.status.success(), "args {args:?} failed");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(
            text.contains("用法:"),
            "expected Chinese help for {args:?}, got:\n{text}"
        );
    }

    // 3. Machine JSON stdout (`debug markdown-runtime`) and `config path` stay untouched under zh-CN!
    let md = Command::new(bin)
        .args(["debug", "markdown-runtime"])
        .env("VESICLE_LANG", "zh-CN")
        .output()
        .expect("run debug markdown-runtime");
    assert!(md.status.success());
    let md_json: Value = serde_json::from_slice(&md.stdout).expect("valid JSON output");
    assert_eq!(md_json["ok"], Value::Bool(true));

    let cfg_home = TempDir::new().unwrap();
    let cfg_path = Command::new(bin)
        .args(["config", "path"])
        .env("VESICLE_LANG", "zh-CN")
        .env("VESICLE_CONFIG_DIR", cfg_home.path())
        .output()
        .expect("run config path");
    assert!(cfg_path.status.success());
    let printed = String::from_utf8(cfg_path.stdout).unwrap();
    assert_eq!(printed.trim(), cfg_home.path().to_string_lossy());
}
