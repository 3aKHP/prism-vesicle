use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use vesicle_agent_loop::{
    executor::filesystem_tool_definitions,
    provider::{
        ModelRef, ProviderAdapter, ProviderStream, ProviderStreamEvent, ToolCall, VesicleRequest,
        VesicleResponse,
    },
};
use vesicle_harness::load_selection;
use vesicle_permissions::{
    PermissionMode, PermissionResolution, PermissionRuntimeOptions, ToolPermissionBroker, timestamp,
};
use vesicle_session::load_session_records;
use vesicle_subagents::{
    AgentCancellation, AgentDelegationMetadata, AgentExecutionMode, AgentInboxState,
    AgentInvocationContext, AgentManager, AgentManagerOptions, AgentRunOutput, AgentRunner,
    AgentSpec, AgentStatus, AgentStore, AgentTerminalStatus, ChildProviderFactory,
    bind_harness_delegation, execute_agent_tool, load_harness_runtime_context,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

struct CapturedRequest {
    system: Vec<String>,
    messages: Vec<String>,
    tool_names: Vec<String>,
}

enum ScriptStep {
    Response(Box<VesicleResponse>),
    Stream(Vec<ProviderStreamEvent>),
}

struct ScriptedChildProvider {
    steps: VecDeque<ScriptStep>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl ProviderAdapter for ScriptedChildProvider {
    fn complete(&mut self, request: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        self.record(request);
        match self.steps.pop_front() {
            Some(ScriptStep::Response(resp)) => Ok(*resp),
            Some(ScriptStep::Stream(_)) => unreachable!("stream steps handled in stream()"),
            None => Err("Scripted provider exhausted.".into()),
        }
    }

    fn stream<'a>(&'a mut self, request: &'a VesicleRequest<'_>) -> Option<ProviderStream<'a>> {
        if !matches!(self.steps.front(), Some(ScriptStep::Stream(_))) {
            return None;
        }
        self.record(request);
        let Some(ScriptStep::Stream(events)) = self.steps.pop_front() else {
            unreachable!()
        };
        Some(Box::new(events.into_iter().map(Ok)))
    }
}

impl ScriptedChildProvider {
    fn record(&self, request: &VesicleRequest<'_>) {
        self.captured.lock().unwrap().push(CapturedRequest {
            system: request.system.to_vec(),
            messages: request.messages.iter().map(|m| m.content.clone()).collect(),
            tool_names: request.tools.iter().map(|t| t.name().to_owned()).collect(),
        });
    }
}

fn base_invocation(
    project: &Path,
    user_cfg: &Path,
    permission: PermissionRuntimeOptions,
    broker: Option<Arc<ToolPermissionBroker>>,
    provider_factory: Option<ChildProviderFactory>,
) -> AgentInvocationContext {
    let bundle = repo_root();
    let selection = load_selection(project, user_cfg, &bundle).unwrap();
    let harness = Arc::new(load_harness_runtime_context(&selection).unwrap());
    AgentInvocationContext {
        root_dir: project.to_path_buf(),
        user_config_dir: user_cfg.to_path_buf(),
        bundle_dir: bundle,
        parent_engine: "etl".into(),
        model: ModelRef {
            provider: "test".into(),
            model: "test-model".into(),
        },
        provider_protocol: "openai-chat-compatible".into(),
        vision_enabled: false,
        built_in_search_enabled: false,
        generation: None,
        parent_tool_definitions: filesystem_tool_definitions(),
        parent_system_prompt: "parent system prompt".into(),
        parent_messages: Vec::new(),
        parent_signal: None,
        before_mutation: None,
        permission,
        permission_broker: broker,
        harness: Some(harness),
        extra_tools: None,
        provider_factory,
    }
}

fn simple_response(id: &str, content: &str, tool_calls: Vec<ToolCall>) -> VesicleResponse {
    VesicleResponse {
        id: id.into(),
        content: content.into(),
        reasoning_content: None,
        thinking_blocks: None,
        tool_calls,
        finish_reason: Some("stop".into()),
        provider_state: None,
        web_search: None,
        usage: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_and_background_child_runs_persist_transcripts_and_sanitized_handles() {
    let project = TempDir::new().unwrap();
    let user_cfg = TempDir::new().unwrap();
    fs::create_dir_all(project.path().join("source_materials")).unwrap();
    fs::write(
        project.path().join("source_materials").join("clue.md"),
        "The lighthouse kept burning.",
    )
    .unwrap();

    let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
    let captured_ref = Arc::clone(&captured);
    let factory: ChildProviderFactory = Arc::new(move |_| {
        let mut steps = VecDeque::new();
        steps.push_back(ScriptStep::Stream(vec![
            ProviderStreamEvent::AttemptStarted { attempt: 1 },
            ProviderStreamEvent::ToolCallCandidate {
                attempt: 1,
                tool_call: ToolCall {
                    id: "call-read".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "source_materials/clue.md"}).to_string(),
                },
            },
            ProviderStreamEvent::Complete {
                attempt: Some(1),
                response: Box::new(simple_response(
                    "child-r1",
                    "",
                    vec![ToolCall {
                        id: "call-read".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "source_materials/clue.md"}).to_string(),
                    }],
                )),
            },
        ]));
        steps.push_back(ScriptStep::Response(Box::new(simple_response(
            "child-r2",
            "Found lighthouse clue.",
            Vec::new(),
        ))));
        Ok(Box::new(ScriptedChildProvider {
            steps,
            captured: Arc::clone(&captured_ref),
        }))
    });

    let store = AgentStore::new(project.path());
    let manager =
        AgentManager::with_default_runner(store.clone(), AgentManagerOptions::default()).unwrap();
    let invocation = base_invocation(
        project.path(),
        user_cfg.path(),
        PermissionRuntimeOptions::default(),
        None,
        Some(factory),
    );

    // Foreground spawn with ANSI/control chars in description.
    let fg_call = ToolCall {
        id: "call-fg".into(),
        name: "spawn_agent".into(),
        arguments: json!({
            "profile": "explore",
            "description": "Explore\n\u{001b}[31m  sources   now",
            "prompt": "Read source_materials/clue.md.",
            "mode": "foreground"
        })
        .to_string(),
    };
    let fg_result = execute_agent_tool(&fg_call, &manager, "parent-1", invocation.clone()).await;
    assert!(fg_result.ok, "foreground failed: {}", fg_result.content);
    let fg_body: Value = serde_json::from_str(&fg_result.content).unwrap();
    assert_eq!(fg_body["agent_id"], "explore-1");
    assert_eq!(fg_body["content"], "Found lighthouse clue.");
    assert_eq!(fg_body["description"], "Explore sources now");
    assert!(!fg_result.content.contains("run_"));

    // Verify child saw <project_state>, no spawn_agent, and real file contents.
    {
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0].system.iter().any(|s| s.contains("<project_state>")));
        assert!(!reqs[0].tool_names.contains(&"spawn_agent".to_owned()));
        assert!(
            reqs[1]
                .messages
                .iter()
                .any(|m| m.contains("lighthouse kept burning"))
        );
    }

    // Verify durable child session transcript was written with subagent metadata.
    let meta = store
        .resolve_reference("parent-1", "explore-1")
        .unwrap()
        .unwrap();
    let child_session_id = meta.child_session_id.as_deref().unwrap();
    let records = load_session_records(project.path(), child_session_id).unwrap();
    assert_eq!(records[0]["metadata"]["kind"], "subagent-session");
    assert_eq!(records[0]["metadata"]["handle"], "explore-1");
    assert!(
        records
            .iter()
            .any(|r| r["metadata"]["kind"] == "subagent-tool-result" && r["metadata"]["ok"] == true)
    );

    // Background spawn returns accepted immediately and explicit wait acknowledges inbox.
    let bg_call = ToolCall {
        id: "call-bg".into(),
        name: "spawn_agent".into(),
        arguments: json!({
            "profile": "explore",
            "description": "Background explore",
            "prompt": "Read clue again.",
            "mode": "background"
        })
        .to_string(),
    };
    let bg_result = execute_agent_tool(&bg_call, &manager, "parent-1", invocation.clone()).await;
    assert!(bg_result.ok);
    let bg_body: Value = serde_json::from_str(&bg_result.content).unwrap();
    assert_eq!(bg_body["status"], "accepted");
    assert_eq!(bg_body["agent_id"], "explore-2");

    let wait_call = ToolCall {
        id: "call-wait".into(),
        name: "wait_agent".into(),
        arguments: json!({"agent_id": "explore-2"}).to_string(),
    };
    let waited = execute_agent_tool(&wait_call, &manager, "parent-1", invocation).await;
    assert!(waited.ok);
    assert!(waited.content.contains("Found lighthouse clue."));
    assert!(
        store
            .list_inbox("parent-1", Some(AgentInboxState::Pending))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .list_inbox("parent-1", Some(AgentInboxState::Acknowledged))
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_permission_mode_relays_child_writes_through_parent_broker_before_disk_write() {
    let project = TempDir::new().unwrap();
    let user_cfg = TempDir::new().unwrap();
    fs::create_dir_all(project.path().join("workspace")).unwrap();

    let make_writer_factory = |target: &'static str, body: &'static str| -> ChildProviderFactory {
        Arc::new(move |_| {
            let mut steps = VecDeque::new();
            steps.push_back(ScriptStep::Response(Box::new(simple_response(
                "r1",
                "",
                vec![ToolCall {
                    id: "call-write".into(),
                    name: "write_file".into(),
                    arguments: json!({"path": target, "content": body}).to_string(),
                }],
            ))));
            steps.push_back(ScriptStep::Response(Box::new(simple_response(
                "r2",
                "finished",
                Vec::new(),
            ))));
            Ok(Box::new(ScriptedChildProvider {
                steps,
                captured: Arc::default(),
            }))
        })
    };

    let broker = Arc::new(ToolPermissionBroker::default());
    let store = AgentStore::new(project.path());
    let manager =
        AgentManager::with_default_runner(store.clone(), AgentManagerOptions::default()).unwrap();

    // Case 1: Parent rejects child write -> file must NEVER be created on disk.
    let denied_path = project.path().join("workspace").join("denied.md");
    let inv_deny = base_invocation(
        project.path(),
        user_cfg.path(),
        PermissionRuntimeOptions {
            mode: PermissionMode::Manual,
            ..PermissionRuntimeOptions::default()
        },
        Some(Arc::clone(&broker)),
        Some(make_writer_factory(
            "workspace/denied.md",
            "should not exist",
        )),
    );
    let mut denied_child = manager
        .spawn(
            AgentSpec {
                profile_id: "general".into(),
                description: "Denied write".into(),
                prompt: "Write file.".into(),
                mode: AgentExecutionMode::Foreground,
                parent_session_id: "parent-perm".into(),
                parent_tool_call_id: "call-deny".into(),
                delegation: None,
                delegation_failure: None,
            },
            Some(inv_deny),
        )
        .unwrap();

    // Poll until broker receives the relayed request.
    let req = loop {
        if let Some(active) = broker.active() {
            break active;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert_eq!(req.tool_name, "write_file");
    assert_eq!(req.mode, PermissionMode::Manual);
    let req_agent = req.agent.as_ref().expect("agent attribution");
    assert_eq!(req_agent.handle, "general-1");
    assert_eq!(req_agent.parent_session_id, "parent-perm");
    assert!(
        !denied_path.exists(),
        "file must not exist before parent decides"
    );

    assert!(broker.resolve(
        &req.id,
        PermissionResolution::Reject {
            feedback: Some("Do not touch workspace.".into()),
            resolved_at: timestamp(),
        }
    ));
    let deny_terminal = denied_child.wait().await;
    assert_eq!(deny_terminal.status, AgentTerminalStatus::Completed);
    assert!(
        !denied_path.exists(),
        "rejected child write must never touch disk"
    );
    let child_records = load_session_records(
        project.path(),
        deny_terminal.child_session_id.as_deref().unwrap(),
    )
    .unwrap();
    assert!(child_records.iter().any(|r| {
        r["metadata"]["kind"] == "permission-resolution" && r["metadata"]["decision"] == "reject"
    }));
    assert!(child_records.iter().any(|r| {
        r["metadata"]["kind"] == "subagent-tool-result" && r["metadata"]["ok"] == false
    }));

    // Case 2: Parent approves child write -> file is written only after AllowOnce.
    let approved_path = project.path().join("workspace").join("approved.md");
    let inv_allow = base_invocation(
        project.path(),
        user_cfg.path(),
        PermissionRuntimeOptions {
            mode: PermissionMode::Manual,
            ..PermissionRuntimeOptions::default()
        },
        Some(Arc::clone(&broker)),
        Some(make_writer_factory(
            "workspace/approved.md",
            "approved text",
        )),
    );
    let mut allowed_child = manager
        .spawn(
            AgentSpec {
                profile_id: "general".into(),
                description: "Approved write".into(),
                prompt: "Write file.".into(),
                mode: AgentExecutionMode::Foreground,
                parent_session_id: "parent-perm".into(),
                parent_tool_call_id: "call-allow".into(),
                delegation: None,
                delegation_failure: None,
            },
            Some(inv_allow),
        )
        .unwrap();

    let req = loop {
        if let Some(active) = broker.active() {
            break active;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    assert!(
        !approved_path.exists(),
        "file must not exist before approval"
    );
    assert!(broker.resolve(
        &req.id,
        PermissionResolution::AllowOnce {
            resolved_at: timestamp(),
        }
    ));
    let allow_terminal = allowed_child.wait().await;
    assert_eq!(allow_terminal.status, AgentTerminalStatus::Completed);
    assert_eq!(fs::read_to_string(&approved_path).unwrap(), "approved text");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforces_concurrency_cap_and_path_ownership_conflicts() {
    let project = TempDir::new().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());

    let active_r = Arc::clone(&active);
    let peak_r = Arc::clone(&peak);
    let gate_r = Arc::clone(&gate);
    let runner: AgentRunner = Arc::new(move |ctx| {
        let active = Arc::clone(&active_r);
        let peak = Arc::clone(&peak_r);
        let gate = Arc::clone(&gate_r);
        Box::pin(async move {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            gate.notified().await;
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(AgentRunOutput {
                content: ctx.run_id,
                ..AgentRunOutput::default()
            })
        })
    });

    let manager = AgentManager::new(
        AgentStore::new(project.path()),
        runner,
        AgentManagerOptions {
            max_concurrent: 2,
            on_event: None,
        },
    )
    .unwrap();

    let mut a = manager
        .spawn(test_spec("a", AgentExecutionMode::Foreground), None)
        .unwrap();
    let mut b = manager
        .spawn(test_spec("b", AgentExecutionMode::Foreground), None)
        .unwrap();
    let mut c = manager
        .spawn(test_spec("c", AgentExecutionMode::Foreground), None)
        .unwrap();

    while peak.load(Ordering::SeqCst) < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(active.load(Ordering::SeqCst), 2);

    gate.notify_waiters();
    tokio::time::sleep(Duration::from_millis(20)).await;
    gate.notify_waiters();
    assert_eq!(a.wait().await.status, AgentTerminalStatus::Completed);
    assert_eq!(b.wait().await.status, AgentTerminalStatus::Completed);
    assert_eq!(c.wait().await.status, AgentTerminalStatus::Completed);
    assert_eq!(peak.load(Ordering::SeqCst), 2);

    // Path ownership conflict between parallel children and parent host mutations.
    let claimed = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let claimed_r = Arc::clone(&claimed);
    let release_r = Arc::clone(&release);
    let writer_runner: AgentRunner = Arc::new(move |ctx| {
        let claimed = Arc::clone(&claimed_r);
        let release = Arc::clone(&release_r);
        Box::pin(async move {
            ctx.claim_mutation(&["novels/volume-01".into()])?;
            claimed.notify_one();
            release.notified().await;
            Ok(AgentRunOutput {
                content: "written".into(),
                ..AgentRunOutput::default()
            })
        })
    });

    let writer_mgr = AgentManager::new(
        AgentStore::new(project.path()),
        writer_runner,
        AgentManagerOptions {
            max_concurrent: 2,
            on_event: None,
        },
    )
    .unwrap();

    let mut first = writer_mgr
        .spawn(test_spec("writer-1", AgentExecutionMode::Background), None)
        .unwrap();
    claimed.notified().await;

    // Second child colliding on same path fails with handle (never run_).
    let mut second = writer_mgr
        .spawn(test_spec("writer-2", AgentExecutionMode::Foreground), None)
        .unwrap();
    let conflict = second.wait().await;
    assert_eq!(conflict.status, AgentTerminalStatus::Failed);
    assert!(conflict.content.contains("write conflict"));
    assert!(conflict.content.contains(&first.handle));
    assert!(!conflict.content.contains("run_"));

    // Parent Engine ancestor and descendant mutations also conflict while child holds lock.
    assert!(
        writer_mgr
            .claim_host_mutation("parent-op", &["novels/volume-01/chapter-01.md".into()])
            .unwrap_err()
            .contains("write conflict")
    );
    assert!(
        writer_mgr
            .claim_host_mutation("parent-op", &["novels".into()])
            .unwrap_err()
            .contains("write conflict")
    );

    release.notify_one();
    assert_eq!(first.wait().await.status, AgentTerminalStatus::Completed);

    // Once child exits, lock is released and parent mutation succeeds.
    writer_mgr
        .claim_host_mutation("parent-op", &["novels/volume-01/chapter-01.md".into()])
        .unwrap();
    writer_mgr.release_host_mutations("parent-op");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messaging_interrupt_queued_cancellation_and_delegation_retry() {
    let project = TempDir::new().unwrap();
    let user_cfg = TempDir::new().unwrap();
    let store = AgentStore::new(project.path());

    // 1. Messaging + parent cancellation propagation (foreground cancelled, background survives).
    let started = Arc::new(Notify::new());
    let started_r = Arc::clone(&started);
    let wait_runner: AgentRunner = Arc::new(move |ctx| {
        let started = Arc::clone(&started_r);
        Box::pin(async move {
            started.notify_one();
            ctx.cancellation.cancelled().await;
            Err("SubAgent was cancelled.".into())
        })
    });
    let mgr = AgentManager::new(
        store.clone(),
        wait_runner,
        AgentManagerOptions {
            max_concurrent: 2,
            on_event: None,
        },
    )
    .unwrap();

    let fg_parent_cancel = AgentCancellation::new();
    let bg_parent_cancel = AgentCancellation::new();
    let mut fg_inv = base_invocation(
        project.path(),
        user_cfg.path(),
        PermissionRuntimeOptions::default(),
        None,
        None,
    );
    fg_inv.parent_signal = Some(fg_parent_cancel.clone());
    let mut bg_inv = fg_inv.clone();
    bg_inv.parent_signal = Some(bg_parent_cancel.clone());

    let mut fg = mgr
        .spawn(
            test_spec("fg-cancel", AgentExecutionMode::Foreground),
            Some(fg_inv),
        )
        .unwrap();
    started.notified().await;
    let mut bg = mgr
        .spawn(
            test_spec("bg-keep", AgentExecutionMode::Background),
            Some(bg_inv),
        )
        .unwrap();
    started.notified().await;

    assert!(mgr.send_message(&bg.handle, "extra note", "parent"));
    fg_parent_cancel.cancel();
    bg_parent_cancel.cancel();

    assert_eq!(fg.wait().await.status, AgentTerminalStatus::Cancelled);
    // Background child must remain active despite parent turn cancellation.
    assert!(
        mgr.list_active(Some("parent"))
            .iter()
            .any(|a| a.run_id == bg.run_id)
    );
    // Explicit interrupt cancels background child and does NOT enqueue inbox result.
    assert!(mgr.interrupt(&bg.handle, "parent"));
    assert_eq!(bg.wait().await.status, AgentTerminalStatus::Cancelled);
    assert!(store.list_inbox("parent", None).unwrap().is_empty());

    // 2. Cancelling a queued child must not leak the running child's slot.
    let release_first = Arc::new(Notify::new());
    let first_started = Arc::new(Notify::new());
    let rel = Arc::clone(&release_first);
    let fst = Arc::clone(&first_started);
    let cap1_runner: AgentRunner = Arc::new(move |ctx| {
        let rel = Arc::clone(&rel);
        let fst = Arc::clone(&fst);
        Box::pin(async move {
            if ctx.spec.description == "first" {
                fst.notify_one();
                rel.notified().await;
            }
            Ok(AgentRunOutput {
                content: ctx.spec.description,
                ..AgentRunOutput::default()
            })
        })
    });
    let cap1_mgr = AgentManager::new(
        store.clone(),
        cap1_runner,
        AgentManagerOptions {
            max_concurrent: 1,
            on_event: None,
        },
    )
    .unwrap();
    let mut first = cap1_mgr
        .spawn(test_spec("first", AgentExecutionMode::Foreground), None)
        .unwrap();
    first_started.notified().await;
    let mut queued = cap1_mgr
        .spawn(test_spec("queued", AgentExecutionMode::Foreground), None)
        .unwrap();
    assert!(cap1_mgr.interrupt(&queued.handle, "parent"));
    assert_eq!(queued.wait().await.status, AgentTerminalStatus::Cancelled);
    assert_eq!(
        cap1_mgr
            .list_active(Some("parent"))
            .into_iter()
            .find(|a| a.run_id == first.run_id)
            .unwrap()
            .status,
        AgentStatus::Running
    );
    release_first.notify_one();
    assert_eq!(first.wait().await.status, AgentTerminalStatus::Completed);

    // 3. Harness delegation retries once on transient error and records attempt history.
    let bundle = repo_root();
    let selection = load_selection(project.path(), user_cfg.path(), &bundle).unwrap();
    let harness = load_harness_runtime_context(&selection).unwrap();
    let bound = bind_harness_delegation(&harness, "weaver-orch", "scene-writer", None).unwrap();

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_r = Arc::clone(&attempts);
    let retry_runner: AgentRunner = Arc::new(move |_| {
        let attempts = Arc::clone(&attempts_r);
        Box::pin(async move {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err("network timeout while contacting provider".into());
            }
            Ok(AgentRunOutput {
                content: "scene drafted on retry".into(),
                ..AgentRunOutput::default()
            })
        })
    });
    let retry_mgr = AgentManager::new(store, retry_runner, AgentManagerOptions::default()).unwrap();
    let mut delegated = retry_mgr
        .spawn(
            AgentSpec {
                profile_id: "scene-writer".into(),
                description: "Draft scene 1".into(),
                prompt: "Write scene 1.".into(),
                mode: AgentExecutionMode::Foreground,
                parent_session_id: "parent-retry".into(),
                parent_tool_call_id: "call-del".into(),
                delegation: Some(AgentDelegationMetadata { bound, attempt: 1 }),
                delegation_failure: None,
            },
            None,
        )
        .unwrap();
    let outcome = delegated.wait().await;
    assert_eq!(outcome.status, AgentTerminalStatus::Completed);
    assert_eq!(outcome.content, "scene drafted on retry");
    let history = outcome.attempts.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].status, AgentTerminalStatus::Failed);
    assert_eq!(history[1].status, AgentTerminalStatus::Completed);
}

fn test_spec(description: &str, mode: AgentExecutionMode) -> AgentSpec {
    AgentSpec {
        profile_id: "general".into(),
        description: description.into(),
        prompt: description.into(),
        mode,
        parent_session_id: "parent".into(),
        parent_tool_call_id: format!("call-{description}"),
        delegation: None,
        delegation_failure: None,
    }
}
