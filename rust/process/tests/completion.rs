use std::{
    future::{Future, poll_fn},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Poll,
    time::Duration,
};

use tokio::{sync::Notify, time::timeout};
use vesicle_process::{
    manager::ProcessManager,
    runtime::ProcessCancellation,
    scheduler::{ProcessCompletionScheduler, ProcessDeliveryDeferred, ProcessDeliveryError},
    shell_profile::parse_shell_exec_plan,
};

#[tokio::test]
async fn completions_wake_an_idle_parent_and_keep_an_edge_during_delivery() {
    timeout(Duration::from_secs(15), async {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(ProcessManager::open(root.path()).unwrap());
        assert!(ProcessManager::open(root.path()).is_err());
        let mut completions = manager.subscribe_completions();
        let parent = "session";
        let plan = parse_shell_exec_plan(
            r#"{"command":"echo completed","runInBackground":true,"timeoutMs":5000}"#,
            "auto",
        )
        .unwrap();
        let first = manager.start(plan.clone(), parent, "first").unwrap();
        assert_eq!(completions.recv().await.unwrap(), parent);

        let idle = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let scheduler = ProcessCompletionScheduler::new(
            Arc::clone(&manager),
            None,
            {
                let idle = Arc::clone(&idle);
                move |_| idle.load(Ordering::SeqCst)
            },
            {
                let manager = Arc::clone(&manager);
                let entered = Arc::clone(&entered);
                let release = Arc::clone(&release);
                let attempts = Arc::clone(&attempts);
                move |session, tasks, packet| {
                    assert_eq!(session, parent);
                    assert_eq!(tasks.len(), 1);
                    assert!(packet.contains("completed"));
                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    let manager = Arc::clone(&manager);
                    let entered = Arc::clone(&entered);
                    let release = Arc::clone(&release);
                    Box::pin(async move {
                        match attempt {
                            0 => {
                                return Err(ProcessDeliveryError::Deferred(
                                    ProcessDeliveryDeferred,
                                ));
                            }
                            1 => {
                                assert_eq!(tasks[0].parent_tool_call_id, "first");
                                entered.notify_one();
                                release.notified().await;
                            }
                            2 => assert_eq!(tasks[0].parent_tool_call_id, "second"),
                            _ => panic!("duplicate background delivery"),
                        }
                        manager
                            .mark_notified(&[tasks[0].task_id.clone()])
                            .map_err(ProcessDeliveryError::Failed)
                    })
                }
            },
        );

        scheduler.notify(parent).await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        idle.store(true, Ordering::SeqCst);
        scheduler.notify(parent).await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(!manager.get(&first.task_id).unwrap().notified);

        let delivering = {
            let scheduler = Arc::clone(&scheduler);
            tokio::spawn(async move { scheduler.notify(parent).await })
        };
        entered.notified().await;
        let second = manager.start(plan, parent, "second").unwrap();
        assert_eq!(completions.recv().await.unwrap(), parent);
        let rerun = scheduler.notify(parent);
        tokio::pin!(rerun);
        poll_fn(|cx| {
            assert!(rerun.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        release.notify_one();
        delivering.await.unwrap().unwrap();
        rerun.await.unwrap();

        assert!(manager.get(&first.task_id).unwrap().notified);
        let second = manager
            .wait(&second.task_id, None, &ProcessCancellation::default())
            .await
            .unwrap();
        assert!(second.notified);
        assert!(manager.collect_notifications(parent).is_empty());
        manager.shutdown().await.unwrap();
    })
    .await
    .expect("background delivery exceeded the test deadline");
}

#[cfg(unix)]
#[test]
fn refuses_linked_process_store_directories() {
    use std::{fs, os::unix::fs::symlink};

    let root = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let vesicle = root.path().join(".vesicle");
    symlink(external.path(), &vesicle).unwrap();
    assert!(ProcessManager::open(root.path()).is_err());
    assert!(external.path().read_dir().unwrap().next().is_none());
    fs::remove_file(&vesicle).unwrap();
    fs::create_dir(&vesicle).unwrap();
    symlink(external.path(), vesicle.join("processes")).unwrap();
    assert!(ProcessManager::open(root.path()).is_err());
    assert!(external.path().read_dir().unwrap().next().is_none());
}

#[tokio::test]
async fn scheduler_wakes_a_parent_for_recovered_interrupted_work() {
    use serde_json::json;
    use std::fs;

    let root = tempfile::tempdir().unwrap();
    let store = root.path().join(".vesicle/processes");
    fs::create_dir_all(&store).unwrap();
    let plan = parse_shell_exec_plan(
        r#"{"command":"echo interrupted","runInBackground":true}"#,
        "auto",
    )
    .unwrap();
    fs::write(
        store.join("shell-1.json"),
        json!({
            "taskId": "shell-1", "parentSessionId": "recovered", "parentToolCallId": "old-call",
            "plan": plan, "status": "running", "notified": true,
            "startedAt": "2026-01-01T00:00:00Z", "updatedAt": "2026-01-01T00:00:00Z",
            "durationMs": 1, "stdout": "", "stderr": "", "stdoutTail": "", "stderrTail": "",
            "stdoutBytes": 0, "stderrBytes": 0, "stdoutTruncated": false, "stderrTruncated": false,
        })
        .to_string(),
    )
    .unwrap();
    let manager = Arc::new(ProcessManager::open(root.path()).unwrap());
    let delivered = Arc::new(Notify::new());
    let scheduler = ProcessCompletionScheduler::new(Arc::clone(&manager), None, |_| true, {
        let manager = Arc::clone(&manager);
        let delivered = Arc::clone(&delivered);
        move |parent, tasks, packet| {
            assert_eq!(parent, "recovered");
            assert_eq!(tasks.len(), 1);
            assert!(packet.contains("status=\"interrupted\""));
            let manager = Arc::clone(&manager);
            let delivered = Arc::clone(&delivered);
            Box::pin(async move {
                manager
                    .mark_notified(&[tasks[0].task_id.clone()])
                    .map_err(ProcessDeliveryError::Failed)?;
                delivered.notify_one();
                Ok(())
            })
        }
    });
    let running = tokio::spawn(async move { scheduler.run().await });
    timeout(Duration::from_secs(5), delivered.notified())
        .await
        .unwrap();
    assert!(manager.pending_parent_sessions().is_empty());
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
}
