use std::{fs, path::Path};

use serde_json::{Value, json};
use vesicle_agent_loop::{
    AgentLoop, AgentLoopEvent, LoopOptions, RunPromptResult,
    executor::{
        GuardedFsToolExecutor, HostProcessToolExecutor, ToolExecutor, filesystem_tool_definitions,
    },
    provider::{ModelRef, ProviderAdapter, ToolCall, VesicleRequest, VesicleResponse},
    types::LoopResult,
};
use vesicle_harness::{AssetStack, load_selection};
use vesicle_permissions::{PermissionMode, PermissionResolution};
use vesicle_process::{runtime::ProcessCancellation, shell_profile::parse_shell_exec_plan};
use vesicle_session::{SessionStore, load_session_records};

const SESSION: &str = "fixture";
const FILE: &str = "workspace/story.txt";

#[derive(Default)]
struct Script {
    call: Option<ToolCall>,
    notifications: Vec<String>,
    systems: Vec<String>,
}

impl ProviderAdapter for Script {
    fn complete(&mut self, request: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        self.systems.push(request.system.join("\n\n"));
        self.notifications.extend(
            request
                .messages
                .iter()
                .filter(|message| message.content.starts_with("<background-shell-results>"))
                .map(|message| message.content.clone()),
        );
        Ok(VesicleResponse {
            id: "fixture".into(),
            content: String::new(),
            reasoning_content: None,
            thinking_blocks: None,
            tool_calls: self.call.take().into_iter().collect(),
            finish_reason: None,
            provider_state: None,
            web_search: None,
            usage: None,
        })
    }
}

fn write_call() -> ToolCall {
    ToolCall {
        id: "write".into(),
        name: "write_file".into(),
        arguments: json!({"path": FILE, "content": "new candidate"}).to_string(),
    }
}

fn drive<T>(
    root: &Path,
    on_event: &mut dyn FnMut(AgentLoopEvent),
    operation: impl FnOnce(&mut AgentLoop<'_>) -> LoopResult<T>,
) -> LoopResult<T> {
    let mut provider = Script {
        call: Some(write_call()),
        ..Script::default()
    };
    drive_with(root, on_event, &mut provider, None, operation)
}

fn drive_with<T>(
    root: &Path,
    on_event: &mut dyn FnMut(AgentLoopEvent),
    provider: &mut Script,
    host: Option<&mut HostProcessToolExecutor>,
    operation: impl FnOnce(&mut AgentLoop<'_>) -> LoopResult<T>,
) -> LoopResult<T> {
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let config = root.join("config");
    let selection = load_selection(root, &config, &bundle).unwrap();
    let assets = AssetStack::new(&selection, root, &config, &bundle);
    let mut runner = AgentLoop {
        options: LoopOptions {
            root,
            engine: "etl",
            stop_gates: &[],
            validators: &[],
            user_config: &config,
            model: ModelRef {
                provider: "scripted".into(),
                model: "fixture".into(),
            },
            system: vec![],
            system_suffix: vec![],
            skill_catalog_snapshot: None,
            tools: filesystem_tool_definitions(),
            permission: Default::default(),
            permission_mode_override: None,
            harness: Some(&selection.identity),
        },
        provider,
        prompt_cache: Default::default(),
        auto_compact: None,
        executor: GuardedFsToolExecutor::new(
            &assets,
            host.map(|host| host as &mut dyn ToolExecutor),
        ),
        shell_resolver: None,
        on_event,
    };
    operation(&mut runner)
}

fn append_concurrent(root: &Path) {
    SessionStore::open(root, SESSION)
        .unwrap()
        .append(json!({"role": "system", "content": "Concurrent host append"}))
        .unwrap();
}

#[test]
fn a_concurrent_append_rejects_a_stale_response_or_tool_batch() {
    for assistant_already_committed in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let mut append = |event| match event {
            AgentLoopEvent::ProviderRequest { .. } if !assistant_already_committed => {
                append_concurrent(root)
            }
            AgentLoopEvent::AssistantResponse { .. } if assistant_already_committed => {
                append_concurrent(root)
            }
            _ => {}
        };
        let failure = drive(root, &mut append, |runner| {
            runner.run_prompt(Some(SESSION), "Draft")
        })
        .unwrap_err();
        assert_eq!(failure.code, "session.head_changed");
        let records = load_session_records(root, SESSION).unwrap();
        assert_eq!(records.last().unwrap()["content"], "Concurrent host append");
        assert_eq!(
            records
                .iter()
                .filter(|entry| entry["role"] == "assistant")
                .count(),
            usize::from(assistant_already_committed)
        );
        assert!(records.iter().all(|entry| entry["role"] != "tool"));
        assert!(!root.join(FILE).exists());
    }
}

#[test]
fn a_concurrent_append_prevents_regeneration_from_restoring_a_stale_baseline() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    drive(root, &mut |_| {}, |runner| {
        runner.run_prompt(Some(SESSION), "Draft")
    })
    .unwrap();
    let records = load_session_records(root, SESSION).unwrap();
    let user = records
        .iter()
        .find(|entry| entry["role"] == "user")
        .unwrap()["uuid"]
        .as_str()
        .unwrap();
    let failure = drive(
        root,
        &mut |event| {
            if matches!(event, AgentLoopEvent::PermissionModeRestored { .. }) {
                append_concurrent(root);
            }
        },
        |runner| runner.regenerate_turn(SESSION, user),
    )
    .unwrap_err();
    assert_eq!(failure.code, "session.head_changed");
    assert_eq!(
        fs::read_to_string(root.join(FILE)).unwrap(),
        "new candidate"
    );
    assert_eq!(
        load_session_records(root, SESSION).unwrap().last().unwrap()["content"],
        "Concurrent host append"
    );
}

#[test]
fn failed_notification_write_keeps_the_head_and_replay_waits_for_assistant_commit() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let directory = root.join(".vesicle/processes");
    fs::create_dir_all(&directory).unwrap();
    let state = directory.join("shell-1.json");
    let plan = parse_shell_exec_plan(
        r#"{"command":"echo replay","runInBackground":true}"#,
        "auto",
    )
    .unwrap();
    let fixture = json!({
        "taskId": "shell-1", "parentSessionId": SESSION, "parentToolCallId": "background-call",
        "plan": plan, "status": "completed", "notified": false, "exitCode": 0,
        "startedAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z",
        "durationMs": 1, "stdout": "replay", "stderr": "", "stdoutTail": "replay",
        "stderrTail": "", "stdoutBytes": 6, "stderrBytes": 0, "stdoutTruncated": false,
        "stderrTruncated": false,
    })
    .to_string();
    fs::write(&state, &fixture).unwrap();
    let mut host = HostProcessToolExecutor::new(root, ProcessCancellation::default()).unwrap();

    // A directory at the task destination blocks the notified flip after the
    // session packet is durable.
    fs::remove_file(&state).unwrap();
    fs::create_dir(&state).unwrap();
    let mut provider = Script::default();
    let failure = drive_with(
        root,
        &mut |_| {},
        &mut provider,
        Some(&mut host),
        |runner| runner.run_prompt(Some(SESSION), "First prompt"),
    )
    .unwrap_err();
    assert_eq!(failure.code, "process.store_failed");
    assert!(provider.notifications.is_empty());
    let records = load_session_records(root, SESSION).unwrap();
    assert_eq!(records.last().unwrap()["metadata"]["kind"], "failed-turn");
    let packet = records
        .iter()
        .find(|record| record["metadata"]["kind"] == "background-process-results")
        .unwrap()["content"]
        .as_str()
        .unwrap();
    fs::remove_dir(&state).unwrap();
    fs::write(&state, &fixture).unwrap();

    let flag =
        || serde_json::from_slice::<Value>(&fs::read(&state).unwrap()).unwrap()["notified"].clone();
    let mut conflict = |event| {
        if matches!(event, AgentLoopEvent::ProviderRequest { .. }) {
            assert_eq!(flag(), false);
            append_concurrent(root);
        }
    };
    let failure = drive_with(
        root,
        &mut conflict,
        &mut provider,
        Some(&mut host),
        |runner| runner.run_prompt(Some(SESSION), "Retry with head conflict"),
    )
    .unwrap_err();
    assert_eq!(failure.code, "session.head_changed");
    assert_eq!(flag(), false);
    assert_eq!(provider.notifications, [packet]);

    let mut check_commit = |event| {
        if matches!(event, AgentLoopEvent::AssistantResponse { .. }) {
            assert!(
                load_session_records(root, SESSION)
                    .unwrap()
                    .iter()
                    .any(|record| record["role"] == "assistant")
            );
            assert_eq!(flag(), true);
        }
    };
    drive_with(
        root,
        &mut check_commit,
        &mut provider,
        Some(&mut host),
        |runner| runner.run_prompt(Some(SESSION), "Retry after conflict"),
    )
    .unwrap();
    assert_eq!(provider.notifications, [packet, packet]);
    assert_eq!(
        load_session_records(root, SESSION)
            .unwrap()
            .iter()
            .filter(|record| record["metadata"]["kind"] == "background-process-results")
            .count(),
        1
    );
}

#[test]
fn rejected_turn_start_keeps_the_paused_turn_instructions_frozen() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let file = root.join("VESICLE.md");
    fs::write(&file, "FROZEN_BEFORE_PAUSE").unwrap();
    let call = ToolCall {
        id: "update".into(),
        name: "update_instructions".into(),
        arguments: json!({
            "scope": "project", "engine": "all", "action": "write",
            "summary": "Update instructions", "content": "update",
        })
        .to_string(),
    };
    let mut provider = Script {
        call: Some(call),
        ..Script::default()
    };
    drive_with(root, &mut |_| {}, &mut provider, None, |runner| {
        runner.options.permission.mode = PermissionMode::Manual;
        let RunPromptResult::NeedsPermission { request, .. } =
            runner.run_prompt(Some(SESSION), "Pause for approval.")?
        else {
            panic!("expected the instruction update to wait for approval");
        };
        fs::write(&file, "DISK_EDIT_DURING_PAUSE").unwrap();
        let failure = runner
            .run_prompt(Some(SESSION), "Try to bypass the pending turn.")
            .unwrap_err();
        assert_eq!(failure.code, "loop.pending_interaction");
        runner.resolve_permission(
            SESSION,
            &request.id,
            None,
            PermissionResolution::Reject {
                feedback: None,
                resolved_at: "2026-07-24T00:00:00.000Z".into(),
            },
        )
    })
    .unwrap();
    assert_eq!(provider.systems.len(), 2);
    assert!(provider.systems[0].contains("FROZEN_BEFORE_PAUSE"));
    assert_eq!(provider.systems[1], provider.systems[0]);
}

#[test]
fn updating_another_engine_still_refreshes_the_live_instruction_snapshot() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let file = root.join("VESICLE.md");
    fs::write(&file, "INITIAL_INSTRUCTIONS").unwrap();
    let call = ToolCall {
        id: "update".into(),
        name: "update_instructions".into(),
        arguments: json!({
            "scope": "project", "engine": "weaver", "action": "write",
            "summary": "Update Weaver instructions", "content": "Weaver only",
        })
        .to_string(),
    };
    let mut provider = Script {
        call: Some(call),
        ..Script::default()
    };
    let mut concurrent_edit = |event| {
        if let AgentLoopEvent::AssistantResponse { tool_calls, .. } = event
            && !tool_calls.is_empty()
        {
            fs::write(&file, "UPDATED_ON_DISK").unwrap();
        }
    };
    drive_with(root, &mut concurrent_edit, &mut provider, None, |runner| {
        runner.run_prompt(Some(SESSION), "Update Weaver.")
    })
    .unwrap();
    assert!(provider.systems[0].contains("INITIAL_INSTRUCTIONS"));
    assert!(provider.systems[1].contains("UPDATED_ON_DISK"));
    assert!(!provider.systems[1].contains("Weaver only"));
}
