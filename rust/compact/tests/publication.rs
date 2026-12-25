use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

use serde_json::{Value, json};
use vesicle_compact::{
    AutomaticBudget, Cancellation, CheckpointAccounting, CheckpointInstall, CompactPhase,
    CompactReason, CompactSession, CompactTrigger, CompactionBackend, CompactionSummarizer,
    ModelRef, NativeCompactionHook, PortableCompactionOptions, PortableCompactionOutcome,
    SummaryError, TriggerBudget, UsageSource, VesicleRequest, build_compact_replacement_messages,
    compact_conversation, install_compact_checkpoint, run_portable_compaction, select_replacement,
};
use vesicle_session::{SessionStore, SnapshotOptions, load_session_records, load_session_snapshot};

struct Summary<'a> {
    inspect: &'a mut dyn FnMut(&VesicleRequest<'_>),
}

impl CompactionSummarizer for Summary<'_> {
    fn summarize(
        &mut self,
        request: &VesicleRequest<'_>,
        _: Cancellation<'_>,
    ) -> Result<String, SummaryError> {
        (self.inspect)(request);
        Ok("<summary>Replace the evicted history.</summary>".into())
    }
}

#[derive(Default)]
struct Native {
    calls: usize,
}

impl NativeCompactionHook for Native {
    fn compact(
        &mut self,
        _: &VesicleRequest<'_>,
        _: Cancellation<'_>,
    ) -> Result<Option<Value>, SummaryError> {
        self.calls += 1;
        Err(SummaryError::Failed("native endpoint unavailable".into()))
    }

    fn commit_compact(&mut self) -> Result<(), String> {
        panic!("a failed native operation must not be committed");
    }
}

#[test]
fn refresh_summarizes_only_newly_evicted_messages_and_loses_a_stale_head_race() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let store = SessionStore::create(root, "test").unwrap();
    let append = |role, content| {
        store
            .append(json!({"role": role, "content": content}))
            .unwrap()
    };
    append("system", "bootstrap");
    append("user", "old prompt");
    append("assistant", "old reply");
    append("user", "retained prompt");
    append("assistant", "retained reply");

    let session = CompactSession {
        root,
        session_id: "test",
        engine: "etl",
        model: &ModelRef {
            provider: "fixture".into(),
            model: "fixture".into(),
        },
        system: &["summary system".into()],
        generation: None,
        instructions: Some("Preserve the decision."),
        context_window: None,
        cancellation: Cancellation::default(),
    };
    let mut native = Native::default();
    let first = compact_conversation(
        &session,
        &mut CompactionBackend {
            summarizer: &mut Summary {
                inspect: &mut |request| {
                    assert!(request.tools.is_empty());
                    let contents: Vec<_> = request
                        .messages
                        .iter()
                        .map(|message| message.content.as_str())
                        .collect();
                    assert_eq!(&contents[..contents.len() - 1], ["old prompt", "old reply"]);
                    assert!(
                        contents
                            .last()
                            .unwrap()
                            .contains("Additional summary instructions:\nPreserve the decision.")
                    );
                },
            },
            native_hook: Some(&mut native),
        },
    )
    .unwrap();
    assert_eq!(native.calls, 1);
    assert_eq!(first.snapshot["messages"].as_array().unwrap().len(), 3);
    append("user", "new prompt");
    append("assistant", "new reply");
    let old_records = load_session_records(root, "test").unwrap();
    let failure = compact_conversation(
        &session,
        &mut CompactionBackend {
            summarizer: &mut Summary {
                inspect: &mut |request| {
                    let contents: Vec<_> = request
                        .messages
                        .iter()
                        .map(|message| message.content.as_str())
                        .collect();
                    assert_eq!(
                        &contents[..contents.len() - 1],
                        ["retained prompt", "retained reply"]
                    );
                    assert!(
                        contents
                            .last()
                            .unwrap()
                            .contains("Previous summary:\nReplace the evicted history.")
                    );
                    append("system", "Concurrent host append");
                },
            },
            native_hook: None,
        },
    )
    .unwrap_err();
    assert!(failure.message.contains("Session head changed"));
    let records = load_session_records(root, "test").unwrap();
    assert_eq!(&records[..records.len() - 1], old_records);
    let head = records.last().unwrap();
    assert_eq!(head["content"], "Concurrent host append");
    let snapshot = load_session_snapshot(root, "test", SnapshotOptions::default()).unwrap();
    assert_eq!(snapshot["headUuid"], head["uuid"]);
    assert_eq!(
        snapshot["messages"].as_array().unwrap().last().unwrap()["content"],
        "new reply"
    );
}

fn seed_two_turns(root: &Path) -> SessionStore {
    let store = SessionStore::create(root, "test").unwrap();
    store
        .append_many(vec![
            json!({"role": "user", "content": "Old prompt"}),
            json!({"role": "assistant", "content": "Old reply"}),
            json!({"role": "user", "content": "Recent prompt"}),
            json!({"role": "assistant", "content": "Recent reply"}),
        ])
        .unwrap();
    store
}

#[test]
fn cancellation_while_waiting_for_the_append_lock_keeps_the_original_head() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let store = seed_two_turns(root);
    let before = load_session_records(root, "test").unwrap();
    let selection = select_replacement(&before).unwrap().unwrap();
    let cancelled = AtomicBool::new(false);
    let model = ModelRef {
        provider: "fixture".into(),
        model: "fixture".into(),
    };
    let install = CheckpointInstall {
        selection: &selection,
        summary: "Old history",
        replacement_messages: build_compact_replacement_messages(&selection, "Old history", &[])
            .unwrap(),
        native_projection: None,
        model: &model,
        engine: "etl",
        trigger: CompactTrigger::Manual,
        phase: CompactPhase::Manual,
        reason: CompactReason::Requested,
        accounting: CheckpointAccounting {
            context_window: None,
            soft_trigger_tokens: None,
            hard_input_ceiling_tokens: None,
            before_tokens: None,
            before_source: UsageSource::Unknown,
            projected_after_tokens: None,
        },
        cancellation: Cancellation::Flag(&cancelled),
    };
    thread::scope(|scope| {
        let (started, ready) = mpsc::channel();
        let writer = store
            .with_expected_head(&selection.source_head_uuid, || {
                let store = &store;
                let writer = scope.spawn(move || {
                    started.send(()).unwrap();
                    install_compact_checkpoint(store, install)
                });
                ready.recv().unwrap();
                cancelled.store(true, Ordering::Release);
                Ok(writer)
            })
            .unwrap();
        assert_eq!(
            writer.join().unwrap().unwrap_err().code,
            "compact.cancelled"
        );
    });
    assert_eq!(load_session_records(root, "test").unwrap(), before);
}

struct CancellingNative<'a>(&'a AtomicBool);

impl NativeCompactionHook for CancellingNative<'_> {
    fn compact(
        &mut self,
        _: &VesicleRequest<'_>,
        _: Cancellation<'_>,
    ) -> Result<Option<Value>, SummaryError> {
        self.0.store(true, Ordering::Release);
        Err(SummaryError::Failed("native interrupted".into()))
    }
}

#[test]
fn cancellation_during_native_compaction_precedes_replacement_validation() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    seed_two_turns(root);
    let before = load_session_records(root, "test").unwrap();
    let cancelled = AtomicBool::new(false);
    let outcome = run_portable_compaction(
        &CompactSession {
            root,
            session_id: "test",
            engine: "etl",
            model: &ModelRef {
                provider: "fixture".into(),
                model: "fixture".into(),
            },
            system: &[],
            generation: None,
            instructions: None,
            context_window: Some(100.0),
            cancellation: Cancellation::Flag(&cancelled),
        },
        PortableCompactionOptions {
            expected_head: before.last().unwrap()["uuid"].as_str(),
            trigger: CompactTrigger::Auto,
            phase: CompactPhase::PreTurn,
            reason: CompactReason::HardCeiling,
            reattach: &[],
            lost_skills: &[],
            automatic_budget: Some(AutomaticBudget {
                check: TriggerBudget {
                    projected_tokens: 120.0,
                    usage_source: UsageSource::Estimated,
                    soft_trigger_tokens: 80.0,
                    hard_input_ceiling_tokens: 100.0,
                },
                before_estimate_tokens: Some(120.0),
                estimate_replacement_tokens: &|_| {
                    panic!("a cancelled checkpoint must not be sized")
                },
                project_replacement_tokens: &|estimate| estimate,
            }),
        },
        &mut CompactionBackend {
            summarizer: &mut Summary {
                inspect: &mut |_| {},
            },
            native_hook: Some(&mut CancellingNative(&cancelled)),
        },
    )
    .unwrap();
    assert!(matches!(
        outcome,
        PortableCompactionOutcome::Cancelled { .. }
    ));
    assert_eq!(load_session_records(root, "test").unwrap(), before);
}

#[test]
fn low_level_compaction_fails_closed_when_active_skills_lack_reattach_or_loss_plan() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let store = seed_two_turns(root);
    store
        .append(json!({
            "role": "user",
            "content": "Activate.",
            "metadata": { "kind": "skill-activation", "name": "demo", "contentHash": "a".repeat(64) }
        }))
        .unwrap();
    let before = load_session_records(root, "test").unwrap();
    let session = CompactSession {
        root,
        session_id: "test",
        engine: "etl",
        model: &ModelRef {
            provider: "fixture".into(),
            model: "fixture".into(),
        },
        system: &[],
        generation: None,
        instructions: None,
        context_window: None,
        cancellation: Cancellation::default(),
    };
    let error = compact_conversation(
        &session,
        &mut CompactionBackend {
            summarizer: &mut Summary {
                inspect: &mut |_| panic!("summarizer must not run when active skills lack a plan"),
            },
            native_hook: None,
        },
    )
    .unwrap_err();
    assert_eq!(error.code, "compact.failed");
    assert!(error.message.contains("Active Skills require reattachment"));
    assert_eq!(load_session_records(root, "test").unwrap(), before);
}
