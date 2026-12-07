use std::{fs, path::Path};

use serde_json::json;
use vesicle_agent_loop::{
    AgentLoop, AgentLoopEvent, LoopOptions,
    executor::{GuardedFsToolExecutor, filesystem_tool_definitions},
    provider::{ModelRef, ProviderAdapter, ToolCall, VesicleRequest, VesicleResponse},
    types::LoopResult,
};
use vesicle_harness::{AssetStack, load_selection};
use vesicle_session::{SessionStore, load_session_records};

const SESSION: &str = "fixture";
const FILE: &str = "workspace/story.txt";

struct Script(Option<ToolCall>);

impl ProviderAdapter for Script {
    fn complete(&mut self, _: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        Ok(VesicleResponse {
            id: "fixture".into(),
            content: String::new(),
            reasoning_content: None,
            thinking_blocks: None,
            tool_calls: self.0.take().into_iter().collect(),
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
    let bundle = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let config = root.join("config");
    let selection = load_selection(root, &config, &bundle).unwrap();
    let assets = AssetStack::new(&selection, root, &config, &bundle);
    let mut provider = Script(Some(write_call()));
    let mut runner = AgentLoop {
        options: LoopOptions {
            root,
            engine: "etl",
            stop_gates: &[],
            model: ModelRef {
                provider: "scripted".into(),
                model: "fixture".into(),
            },
            system: vec![],
            tools: filesystem_tool_definitions(),
            permission: Default::default(),
            permission_mode_override: None,
            harness: Some(&selection.identity),
        },
        provider: &mut provider,
        executor: GuardedFsToolExecutor::new(&assets, None),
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
