use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tokio::{
    sync::{broadcast, watch},
    time,
};
use vesicle_permissions::{ProcessExecutionPlan, timestamp};
use vesicle_tools::guarded_fs::{Directory, Kind};

use crate::runtime::{
    MAX_PROCESS_STREAM_BYTES, MAX_TAIL_CHARS, ProcessCancellation, ProcessExecutionResult,
    ProcessOptions, ProcessOutput, start_process_plan,
};

// JSON can escape a captured byte as six characters, including in the tails.
const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundProcessStatus {
    Running,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
    Interrupted,
}

impl BackgroundProcessStatus {
    pub fn from_result(result: &ProcessExecutionResult) -> Self {
        if result.timed_out {
            Self::TimedOut
        } else if result.aborted {
            Self::Cancelled
        } else if result.exit_code == Some(0) {
            Self::Completed
        } else {
            Self::Failed
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundProcessState {
    pub task_id: String,
    pub parent_session_id: String,
    pub parent_tool_call_id: String,
    pub plan: ProcessExecutionPlan,
    pub status: BackgroundProcessStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    pub started_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    #[serde(flatten)]
    pub output: ProcessOutput,
    pub notified: bool,
}

struct Task {
    state: Mutex<BackgroundProcessState>,
    cancellation: ProcessCancellation,
    settled: watch::Sender<Option<Result<(), String>>>,
}

impl Task {
    fn new(state: BackgroundProcessState) -> Self {
        let settled = (state.status != BackgroundProcessStatus::Running).then_some(Ok(()));
        Self {
            state: Mutex::new(state),
            cancellation: ProcessCancellation::default(),
            settled: watch::Sender::new(settled),
        }
    }

    fn snapshot(&self) -> BackgroundProcessState {
        self.state.lock().expect("process state").clone()
    }

    async fn wait(&self) -> Result<(), String> {
        let mut updates = self.settled.subscribe();
        updates
            .wait_for(Option::is_some)
            .await
            .expect("task retains sender")
            .as_ref()
            .expect("settled outcome")
            .clone()
    }

    fn update(
        &self,
        store: &ProcessStore,
        change: impl FnOnce(&mut BackgroundProcessState),
    ) -> Result<(), String> {
        let mut current = self.state.lock().expect("process state");
        let mut next = current.clone();
        change(&mut next);
        next.updated_at = timestamp();
        store.persist(&next)?;
        *current = next;
        Ok(())
    }
}

struct ProcessStore {
    directory: Directory,
    _lock: File,
}

impl ProcessStore {
    fn persist(&self, state: &BackgroundProcessState) -> Result<(), String> {
        let mut bytes = serde_json::to_vec_pretty(state).map_err(|error| error.to_string())?;
        bytes.push(b'\n');
        self.directory
            .write_regular(&format!("{}.json", state.task_id), &bytes, Some(0o600))
    }
}

struct Tasks {
    by_id: HashMap<String, Arc<Task>>,
    next_ordinal: u64,
    shutting_down: bool,
}

/// One manager owns a project's process store for its lifetime. Call shutdown
/// before closing its Tokio runtime to persist the final cancellation results.
pub struct ProcessManager {
    root: PathBuf,
    store: Arc<ProcessStore>,
    tasks: Mutex<Tasks>,
    completed: broadcast::Sender<String>,
}

impl ProcessManager {
    pub fn open(root: &Path) -> Result<Self, String> {
        let root = root.canonicalize().map_err(|error| error.to_string())?;
        let project = Directory::open(&root).map_err(|error| error.to_string())?;
        let vesicle = open_or_create(&project, ".vesicle")?;
        let directory = open_or_create(&vesicle, "processes")?;
        let lock = directory
            .try_lock_file("manager.lock")
            .map_err(|error| format!("Cannot lock the project process store: {error}"))?;
        let store = Arc::new(ProcessStore {
            directory,
            _lock: lock,
        });
        let mut by_id = HashMap::new();
        let mut next_ordinal = 1;
        for name in store.directory.names().map_err(|error| error.to_string())? {
            let Some((id, ordinal)) = parse_filename(&name) else {
                continue;
            };
            if store
                .directory
                .info(&name)
                .map_err(|error| error.to_string())?
                .is_none_or(|entry| entry.kind != Kind::File)
            {
                continue;
            }
            next_ordinal = next_ordinal.max(ordinal.saturating_add(1));
            let mut bytes = Vec::new();
            store
                .directory
                .read_regular(&name)?
                .take(MAX_STATE_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|error| error.to_string())?;
            if bytes.len() > MAX_STATE_BYTES {
                continue;
            }
            let Ok(mut state) = serde_json::from_slice::<BackgroundProcessState>(&bytes) else {
                continue;
            };
            if state.task_id != id || state.plan.command.is_empty() || !valid_output(&state.output)
            {
                continue;
            }
            if state.status == BackgroundProcessStatus::Running {
                interrupt(&mut state, None);
                state.updated_at = timestamp();
                store.persist(&state)?;
            }
            by_id.insert(id.into(), Arc::new(Task::new(state)));
        }
        Ok(Self {
            root,
            store,
            tasks: Mutex::new(Tasks {
                by_id,
                next_ordinal,
                shutting_down: false,
            }),
            completed: broadcast::channel(64).0,
        })
    }

    /// Subscribe to terminal updates. Each event carries the parent session ID.
    pub fn subscribe_completions(&self) -> broadcast::Receiver<String> {
        self.completed.subscribe()
    }

    pub fn start(
        &self,
        plan: ProcessExecutionPlan,
        parent_session_id: &str,
        parent_tool_call_id: &str,
    ) -> Result<BackgroundProcessState, String> {
        let mut tasks = self.tasks.lock().expect("process tasks");
        if tasks.shutting_down {
            return Err("The shell process manager is shutting down.".into());
        }
        let ordinal = tasks.next_ordinal;
        tasks.next_ordinal = ordinal
            .checked_add(1)
            .ok_or("Background shell task ids exhausted.")?;
        let now = timestamp();
        let state = BackgroundProcessState {
            task_id: format!("shell-{ordinal}"),
            parent_session_id: parent_session_id.into(),
            parent_tool_call_id: parent_tool_call_id.into(),
            plan,
            status: BackgroundProcessStatus::Running,
            pid: None,
            started_at: now.clone(),
            updated_at: now,
            completed_at: None,
            exit_code: None,
            duration_ms: 0,
            output: ProcessOutput::default(),
            notified: false,
        };
        self.store.persist(&state)?;
        let task = Arc::new(Task::new(state.clone()));
        tasks.by_id.insert(state.task_id.clone(), Arc::clone(&task));

        let options = ProcessOptions {
            cancellation: task.cancellation.clone(),
            ..ProcessOptions::default()
        };
        let mut handle = match start_process_plan(&self.root, &state.plan, options) {
            Ok(handle) => handle,
            Err(error) => {
                let outcome = task.update(&self.store, |state| interrupt(state, Some(&error)));
                task.settled.send_replace(Some(outcome.clone()));
                outcome?;
                let _ = self.completed.send(state.parent_session_id);
                return Err(error);
            }
        };
        let saved_pid = task.update(&self.store, |state| state.pid = Some(handle.pid));
        if saved_pid.is_err() {
            task.cancellation.cancel();
        }
        let running = task.snapshot();
        let store = Arc::clone(&self.store);
        let completed = self.completed.clone();
        let parent = state.parent_session_id;
        tokio::spawn(async move {
            let mut progress_tick = time::interval(Duration::from_millis(250));
            progress_tick.tick().await;
            let result = loop {
                tokio::select! {
                    biased;
                    result = handle.wait() => break result,
                    _ = progress_tick.tick() => {
                        let (duration, output) = handle.progress();
                        let _ = task.update(&store, |state| {
                            state.duration_ms = duration;
                            state.output = output;
                        });
                    }
                }
            };
            let outcome = task.update(&store, |state| match result {
                Ok(result) => {
                    state.status = BackgroundProcessStatus::from_result(&result);
                    state.completed_at = Some(timestamp());
                    state.exit_code = result.exit_code;
                    state.duration_ms = result.duration_ms;
                    state.output = result.output;
                }
                Err(error) => interrupt(state, Some(&error.to_string())),
            });
            if outcome.is_ok() {
                let _ = completed.send(parent);
            }
            task.settled.send_replace(Some(outcome));
        });
        saved_pid?;
        Ok(running)
    }

    pub fn get(&self, task_id: &str) -> Option<BackgroundProcessState> {
        self.tasks
            .lock()
            .expect("process tasks")
            .by_id
            .get(task_id)
            .map(|task| task.snapshot())
    }

    pub fn list(&self, parent_session_id: Option<&str>) -> Vec<BackgroundProcessState> {
        let mut states: Vec<_> = self
            .tasks
            .lock()
            .expect("process tasks")
            .by_id
            .values()
            .map(|task| task.snapshot())
            .filter(|state| {
                parent_session_id.is_none_or(|session| state.parent_session_id == session)
            })
            .collect();
        states.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.task_id.cmp(&b.task_id))
        });
        states
    }

    pub async fn wait(
        &self,
        task_id: &str,
        timeout_ms: Option<u32>,
        cancellation: &ProcessCancellation,
    ) -> Result<BackgroundProcessState, String> {
        let task = self.task(task_id)?;
        if task.snapshot().status == BackgroundProcessStatus::Running {
            let wait = async {
                if let Some(ms) = timeout_ms {
                    if let Ok(result) =
                        time::timeout(Duration::from_millis(u64::from(ms)), task.wait()).await
                    {
                        result?;
                    }
                } else {
                    task.wait().await?;
                }
                Ok::<_, String>(())
            };
            tokio::select! {
                result = wait => result?,
                _ = cancellation.cancelled() => return Err("Background shell wait was cancelled.".into()),
            }
        }
        Ok(task.snapshot())
    }

    pub async fn stop(&self, task_id: &str) -> Result<BackgroundProcessState, String> {
        let task = self.task(task_id)?;
        task.cancellation.cancel();
        task.wait().await?;
        Ok(task.snapshot())
    }

    /// Rescan pending work after startup or a lagged completion subscription.
    pub fn pending_parent_sessions(&self) -> Vec<String> {
        self.tasks
            .lock()
            .expect("process tasks")
            .by_id
            .values()
            .filter_map(|task| {
                let state = task.state.lock().expect("process state");
                is_pending(&state).then(|| state.parent_session_id.clone())
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn collect_notifications(&self, parent_session_id: &str) -> Vec<BackgroundProcessState> {
        self.list(Some(parent_session_id))
            .into_iter()
            .filter(is_pending)
            .collect()
    }

    pub fn mark_notified(&self, task_ids: &[String]) -> Result<(), String> {
        self.set_notified(task_ids, true)
    }

    pub fn reset_notified(&self, task_ids: &[String]) -> Result<(), String> {
        self.set_notified(task_ids, false)
    }

    fn set_notified(&self, task_ids: &[String], notified: bool) -> Result<(), String> {
        let tasks = self.tasks.lock().expect("process tasks");
        for task_id in task_ids {
            if let Some(task) = tasks.by_id.get(task_id) {
                let current = task.state.lock().expect("process state").notified;
                if current == notified {
                    continue;
                }
                task.update(&self.store, |state| state.notified = notified)?;
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self) -> Result<(), String> {
        let tasks = self.cancel_all();
        let mut result = Ok(());
        for task in tasks {
            result = result.and(task.wait().await);
        }
        result
    }

    fn cancel_all(&self) -> Vec<Arc<Task>> {
        let mut tasks = self.tasks.lock().expect("process tasks");
        tasks.shutting_down = true;
        tasks
            .by_id
            .values()
            .filter(|task| task.settled.borrow().is_none())
            .map(|task| {
                task.cancellation.cancel();
                Arc::clone(task)
            })
            .collect()
    }

    fn task(&self, id: &str) -> Result<Arc<Task>, String> {
        self.tasks
            .lock()
            .expect("process tasks")
            .by_id
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Unknown background shell task: {id}."))
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

fn is_pending(state: &BackgroundProcessState) -> bool {
    state.status != BackgroundProcessStatus::Running && !state.notified
}

fn valid_output(output: &ProcessOutput) -> bool {
    [&output.stdout, &output.stderr].into_iter().all(|text| {
        // Lossy UTF-8 decoding can replace a single byte with the three-byte U+FFFD.
        text.len() <= 3 * MAX_PROCESS_STREAM_BYTES
            && text.len() - 2 * text.matches('\u{fffd}').count() <= MAX_PROCESS_STREAM_BYTES
    }) && [&output.stdout_tail, &output.stderr_tail]
        .into_iter()
        .all(|tail| tail.encode_utf16().count() <= MAX_TAIL_CHARS)
}

fn parse_filename(name: &str) -> Option<(&str, u64)> {
    let id = name.strip_suffix(".json")?;
    let digits = id.strip_prefix("shell-")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some((id, digits.parse().ok()?))
}

fn open_or_create(parent: &Directory, name: &str) -> Result<Directory, String> {
    match parent.create(name) {
        Ok(()) => parent.sync().map_err(|error| error.to_string())?,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    parent.child(name).map_err(|error| error.to_string())
}

fn interrupt(state: &mut BackgroundProcessState, error: Option<&str>) {
    state.status = BackgroundProcessStatus::Interrupted;
    state.completed_at = Some(timestamp());
    state.notified = false;
    if let Some(error) = error {
        state.output.stderr_tail = error.into();
    }
}
