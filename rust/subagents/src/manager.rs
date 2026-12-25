use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use tokio::{sync::watch, task::JoinHandle};
use vesicle_permissions::{new_uuid, timestamp};

use crate::{
    child_runner::run_child_agent,
    driver::{HarnessAdapterErrorCategory, normalize_harness_adapter_error},
    execution_scheduler::AgentExecutionScheduler,
    handle_allocator::AgentHandleAllocator,
    path_ownership::PathOwnershipTable,
    store::{AgentStore, terminal_result_from_metadata},
    types::{
        AgentAttemptMetadata, AgentCancellation, AgentExecutionMode, AgentInvocationContext,
        AgentMetadata, AgentRunContext, AgentRunOutput, AgentRuntimeEvent, AgentSpec, AgentStatus,
        AgentTerminalResult, AgentTerminalStatus,
    },
};

pub type AgentRunFuture = Pin<Box<dyn Future<Output = Result<AgentRunOutput, String>> + Send>>;
pub type AgentRunner = Arc<dyn Fn(AgentRunContext) -> AgentRunFuture + Send + Sync>;
pub type AgentEventSink = Arc<dyn Fn(AgentRuntimeEvent) + Send + Sync>;

pub const DEFAULT_MAX_CONCURRENT: usize = 4;

struct ActiveAgent {
    metadata: AgentMetadata,
    cancellation: AgentCancellation,
    completion: watch::Receiver<Option<AgentTerminalResult>>,
    messages: Vec<String>,
}

/// Handle returned immediately by `AgentManager::spawn`.
pub struct SpawnedAgent {
    pub run_id: String,
    pub handle: String,
    parent_session_id: String,
    profile_id: String,
    description: String,
    mode: AgentExecutionMode,
    completion: watch::Receiver<Option<AgentTerminalResult>>,
}

impl SpawnedAgent {
    /// Wait for the spawned SubAgent to reach a terminal state. Never panics
    /// even if the supervisor task unexpectedly terminated before publishing.
    pub async fn wait(&mut self) -> AgentTerminalResult {
        match self.completion.wait_for(Option::is_some).await {
            Ok(guard) => guard.as_ref().expect("wait_for guaranteed Some").clone(),
            Err(_) => AgentTerminalResult {
                run_id: self.run_id.clone(),
                handle: self.handle.clone(),
                parent_session_id: self.parent_session_id.clone(),
                profile_id: self.profile_id.clone(),
                description: self.description.clone(),
                mode: self.mode,
                status: AgentTerminalStatus::Failed,
                content: "SubAgent task terminated unexpectedly before publishing a result.".into(),
                child_session_id: None,
                usage: None,
                tool_uses: None,
                delegation: None,
                attempts: None,
                error_category: Some(HarnessAdapterErrorCategory::Failed),
            },
        }
    }
}

/// RAII unwind guard guaranteeing path ownership release, `active` table
/// cleanup, parent-signal forwarder abort, and fallback failure publication
/// even if a custom runner panics.
struct ActiveCleanupGuard {
    manager: Arc<AgentManager>,
    run_id: String,
    handle: String,
    spec: AgentSpec,
    parent_forwarder: Option<JoinHandle<()>>,
    tx: Option<watch::Sender<Option<AgentTerminalResult>>>,
}

impl ActiveCleanupGuard {
    fn complete(mut self, result: AgentTerminalResult) {
        if let Some(forwarder) = self.parent_forwarder.take() {
            forwarder.abort();
        }
        self.manager.path_ownership.release(&self.run_id);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
        self.manager
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.run_id);
    }
}

impl Drop for ActiveCleanupGuard {
    fn drop(&mut self) {
        if let Some(forwarder) = self.parent_forwarder.take() {
            forwarder.abort();
        }
        self.manager.path_ownership.release(&self.run_id);
        let removed = self
            .manager
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.run_id);
        if let Some(tx) = self.tx.take() {
            let content = "SubAgent runner panicked unexpectedly.".to_owned();
            let mut metadata = removed
                .map(|a| a.metadata)
                .unwrap_or_else(|| AgentMetadata {
                    spec: self.spec.clone(),
                    run_id: self.run_id.clone(),
                    handle: self.handle.clone(),
                    status: AgentStatus::Failed,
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
                });
            metadata.status = AgentStatus::Failed;
            metadata.error = Some(content.clone());
            metadata.error_category = Some(HarnessAdapterErrorCategory::Failed);
            metadata.updated_at = timestamp();
            let result = AgentTerminalResult {
                run_id: self.run_id.clone(),
                handle: self.handle.clone(),
                parent_session_id: self.spec.parent_session_id.clone(),
                profile_id: self.spec.profile_id.clone(),
                description: self.spec.description.clone(),
                mode: self.spec.mode,
                status: AgentTerminalStatus::Failed,
                content,
                child_session_id: metadata.child_session_id.clone(),
                usage: metadata.usage.clone(),
                tool_uses: metadata.tool_uses,
                delegation: metadata.spec.delegation.clone(),
                attempts: metadata.attempts.clone(),
                error_category: Some(HarnessAdapterErrorCategory::Failed),
            };
            let _ = self.manager.store.save(&metadata);
            if metadata.spec.mode == AgentExecutionMode::Background {
                let _ = self.manager.store.enqueue(&metadata, &result);
            }
            self.manager.emit(AgentRuntimeEvent::AgentCompleted {
                result: Box::new(result.clone()),
            });
            let _ = tx.send(Some(result));
        }
    }
}

pub struct AgentManagerOptions {
    pub max_concurrent: usize,
    pub on_event: Option<AgentEventSink>,
}

impl Default for AgentManagerOptions {
    fn default() -> Self {
        Self {
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            on_event: None,
        }
    }
}

/// Supervises SubAgent lifecycle, concurrency slots, handle allocation,
/// path ownership locking, cancellation, messaging, and durable completion.
pub struct AgentManager {
    store: AgentStore,
    runner: AgentRunner,
    on_event: Option<AgentEventSink>,
    execution_scheduler: Arc<AgentExecutionScheduler>,
    handle_allocator: AgentHandleAllocator,
    path_ownership: PathOwnershipTable,
    active: Mutex<HashMap<String, ActiveAgent>>,
}

impl AgentManager {
    pub fn new(
        store: AgentStore,
        runner: AgentRunner,
        options: AgentManagerOptions,
    ) -> Result<Arc<Self>, String> {
        let execution_scheduler = AgentExecutionScheduler::new(options.max_concurrent)?;
        let handle_allocator = AgentHandleAllocator::new(store.clone());
        Ok(Arc::new(Self {
            store,
            runner,
            on_event: options.on_event,
            execution_scheduler,
            handle_allocator,
            path_ownership: PathOwnershipTable::new(),
            active: Mutex::default(),
        }))
    }

    /// Construct a manager using the default real child-agent runner.
    pub fn with_default_runner(
        store: AgentStore,
        options: AgentManagerOptions,
    ) -> Result<Arc<Self>, String> {
        let runner: AgentRunner = Arc::new(|context| Box::pin(run_child_agent(context)));
        Self::new(store, runner, options)
    }

    pub fn store(&self) -> &AgentStore {
        &self.store
    }

    pub fn max_concurrent(&self) -> usize {
        self.execution_scheduler.max_concurrent()
    }

    pub fn spawn(
        self: &Arc<Self>,
        spec: AgentSpec,
        invocation: Option<AgentInvocationContext>,
    ) -> Result<SpawnedAgent, String> {
        let run_id = format!("run_{}", new_uuid().map_err(|error| error.to_string())?);
        let handle = self
            .handle_allocator
            .allocate(&spec.parent_session_id, &spec.profile_id)?;
        let now = timestamp();
        let metadata = AgentMetadata {
            spec: spec.clone(),
            run_id: run_id.clone(),
            handle: handle.clone(),
            status: AgentStatus::Created,
            created_at: now.clone(),
            updated_at: now,
            child_session_id: None,
            result: None,
            error: None,
            usage: None,
            tool_uses: None,
            recovery_complete: None,
            attempts: None,
            error_category: None,
        };
        self.store.save(&metadata)?;
        self.emit(AgentRuntimeEvent::AgentCreated {
            agent: Box::new(metadata.clone()),
        });

        let cancellation = AgentCancellation::new();
        let parent_forwarder = if spec.mode == AgentExecutionMode::Foreground {
            if let Some(parent_signal) = invocation
                .as_ref()
                .and_then(|ctx| ctx.parent_signal.clone())
            {
                if parent_signal.is_cancelled() {
                    cancellation.cancel();
                    None
                } else {
                    let child_cancel = cancellation.clone();
                    Some(tokio::spawn(async move {
                        parent_signal.cancelled().await;
                        child_cancel.cancel();
                    }))
                }
            } else {
                None
            }
        } else {
            None
        };

        let (tx, rx) = watch::channel(None);
        {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            active.insert(
                run_id.clone(),
                ActiveAgent {
                    metadata: metadata.clone(),
                    cancellation: cancellation.clone(),
                    completion: rx.clone(),
                    messages: Vec::new(),
                },
            );
        }

        let manager = Arc::clone(self);
        let guard = ActiveCleanupGuard {
            manager: Arc::clone(self),
            run_id: run_id.clone(),
            handle: handle.clone(),
            spec: spec.clone(),
            parent_forwarder,
            tx: Some(tx),
        };
        tokio::spawn(async move {
            let result = manager.execute(metadata, cancellation, invocation).await;
            guard.complete(result);
        });

        Ok(SpawnedAgent {
            run_id,
            handle,
            parent_session_id: spec.parent_session_id,
            profile_id: spec.profile_id,
            description: spec.description,
            mode: spec.mode,
            completion: rx,
        })
    }

    pub fn interrupt(&self, reference: &str, parent_session_id: &str) -> bool {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = find_active(&active, reference, parent_session_id, true) else {
            return false;
        };
        entry.cancellation.cancel();
        true
    }

    pub fn send_message(&self, reference: &str, message: &str, parent_session_id: &str) -> bool {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = find_active_mut(&mut active, reference, parent_session_id, true) else {
            return false;
        };
        entry.messages.push(trimmed.to_owned());
        true
    }

    pub fn list_active(&self, parent_session_id: Option<&str>) -> Vec<AgentMetadata> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        active
            .values()
            .map(|entry| entry.metadata.clone())
            .filter(|agent| {
                parent_session_id.is_none_or(|parent| agent.spec.parent_session_id == parent)
            })
            .collect()
    }

    pub async fn wait(
        &self,
        reference: &str,
        parent_session_id: &str,
    ) -> Result<Option<AgentTerminalResult>, String> {
        let rx = {
            let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            find_active(&active, reference, parent_session_id, false)
                .map(|entry| entry.completion.clone())
        };
        if let Some(mut rx) = rx {
            let result = rx
                .wait_for(Option::is_some)
                .await
                .map_err(|_| "SubAgent completion channel closed.".to_owned())?
                .as_ref()
                .expect("terminal result")
                .clone();
            return Ok(Some(result));
        }
        let Some(metadata) = self.store.resolve_reference(parent_session_id, reference)? else {
            return Ok(None);
        };
        match metadata.status.as_terminal() {
            Some(_) => Ok(Some(terminal_result_from_metadata(&metadata)?)),
            None => Ok(None),
        }
    }

    pub fn report_integrated(&self, result: &AgentTerminalResult) {
        self.emit(AgentRuntimeEvent::AgentIntegrated {
            run_id: result.run_id.clone(),
            handle: result.handle.clone(),
            parent_session_id: result.parent_session_id.clone(),
        });
    }

    pub fn claim_host_mutation(&self, owner_id: &str, paths: &[String]) -> Result<(), String> {
        self.path_ownership
            .claim(&format!("host:{owner_id}"), "the parent Engine", paths)
    }

    pub fn release_host_mutations(&self, owner_id: &str) {
        self.path_ownership.release(&format!("host:{owner_id}"));
    }

    async fn execute(
        self: &Arc<Self>,
        mut metadata: AgentMetadata,
        cancellation: AgentCancellation,
        invocation: Option<AgentInvocationContext>,
    ) -> AgentTerminalResult {
        let delegation_key = metadata
            .spec
            .delegation
            .as_ref()
            .map(|_| metadata.spec.parent_session_id.as_str());

        let lease = match self
            .execution_scheduler
            .acquire(&cancellation, delegation_key)
            .await
        {
            Ok(lease) => lease,
            Err(error) => {
                let result = self.fail_before_or_during(&mut metadata, &cancellation, &error);
                return self.finish(&mut metadata, result);
            }
        };

        let result = self
            .run_with_lease(&mut metadata, &cancellation, invocation)
            .await;

        self.path_ownership.release(&metadata.run_id);
        lease.release();
        result
    }

    async fn run_with_lease(
        self: &Arc<Self>,
        metadata: &mut AgentMetadata,
        cancellation: &AgentCancellation,
        invocation: Option<AgentInvocationContext>,
    ) -> AgentTerminalResult {
        metadata.status = AgentStatus::Running;
        metadata.updated_at = timestamp();
        if let Err(error) = self.store.save(metadata) {
            let result = self.fail_before_or_during(metadata, cancellation, &error);
            return self.finish(metadata, result);
        }
        self.update_active(metadata);
        self.emit(AgentRuntimeEvent::AgentStarted {
            agent: Box::new(metadata.clone()),
        });

        loop {
            let run_id = metadata.run_id.clone();
            let handle = metadata.handle.clone();
            let parent_session_id = metadata.spec.parent_session_id.clone();

            let on_progress = {
                let manager = Arc::clone(self);
                let run_id = run_id.clone();
                let handle = handle.clone();
                let parent_session_id = parent_session_id.clone();
                Arc::new(move |text: String| {
                    manager.emit(AgentRuntimeEvent::AgentProgress {
                        run_id: run_id.clone(),
                        handle: handle.clone(),
                        parent_session_id: parent_session_id.clone(),
                        text,
                    });
                })
            };

            let take_messages = {
                let manager = Arc::clone(self);
                let run_id = run_id.clone();
                Arc::new(move || {
                    let mut active = manager.active.lock().unwrap_or_else(|e| e.into_inner());
                    active
                        .get_mut(&run_id)
                        .map(|entry| std::mem::take(&mut entry.messages))
                        .unwrap_or_default()
                })
            };

            let claim_mutation = {
                let manager = Arc::clone(self);
                let run_id = run_id.clone();
                let handle = handle.clone();
                Arc::new(move |paths: &[String]| {
                    let is_active = manager
                        .active
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .contains_key(&run_id);
                    if !is_active {
                        return Err(format!("SubAgent is no longer active: {handle}."));
                    }
                    manager.path_ownership.claim(&run_id, &handle, paths)
                })
            };

            let register_child_session = {
                let manager = Arc::clone(self);
                let run_id = run_id.clone();
                let handle = handle.clone();
                Arc::new(move |child_session_id: String| {
                    let updated = {
                        let mut active = manager.active.lock().unwrap_or_else(|e| e.into_inner());
                        let Some(entry) = active.get_mut(&run_id) else {
                            return Err(format!("SubAgent is no longer active: {handle}."));
                        };
                        entry.metadata.child_session_id = Some(child_session_id);
                        entry.metadata.updated_at = timestamp();
                        entry.metadata.clone()
                    };
                    manager.store.save(&updated)
                })
            };

            let context = AgentRunContext::new(
                run_id.clone(),
                handle.clone(),
                metadata.spec.clone(),
                cancellation.clone(),
                invocation.clone(),
                on_progress,
                take_messages,
                claim_mutation,
                register_child_session,
            );

            let outcome = (self.runner)(context).await;
            if let Some(latest_child_session) = self
                .active
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&run_id)
                .and_then(|entry| entry.metadata.child_session_id.clone())
            {
                metadata.child_session_id = Some(latest_child_session);
            }

            match outcome {
                Ok(output) => {
                    if let Some(ref delegation) = metadata.spec.delegation {
                        let mut attempts = metadata.attempts.clone().unwrap_or_default();
                        attempts.push(AgentAttemptMetadata {
                            attempt: delegation.attempt,
                            status: AgentTerminalStatus::Completed,
                            finished_at: timestamp(),
                            child_session_id: output
                                .child_session_id
                                .clone()
                                .or_else(|| metadata.child_session_id.clone()),
                            error_category: None,
                            error: None,
                        });
                        metadata.attempts = Some(attempts);
                    }
                    if let Some(child_id) = output.child_session_id.clone() {
                        metadata.child_session_id = Some(child_id);
                    }
                    metadata.status = AgentStatus::Completed;
                    metadata.result = Some(output.content.clone());
                    metadata.usage = output.usage.clone();
                    metadata.tool_uses = output.tool_uses;
                    metadata.updated_at = timestamp();

                    let result = AgentTerminalResult {
                        run_id: metadata.run_id.clone(),
                        handle: metadata.handle.clone(),
                        parent_session_id: metadata.spec.parent_session_id.clone(),
                        profile_id: metadata.spec.profile_id.clone(),
                        description: metadata.spec.description.clone(),
                        mode: metadata.spec.mode,
                        status: AgentTerminalStatus::Completed,
                        content: output.content,
                        child_session_id: metadata.child_session_id.clone(),
                        usage: metadata.usage.clone(),
                        tool_uses: metadata.tool_uses,
                        delegation: metadata.spec.delegation.clone(),
                        attempts: metadata.attempts.clone(),
                        error_category: None,
                    };
                    return self.finish(metadata, result);
                }
                Err(error) => {
                    let cancelled = cancellation.is_cancelled() || is_cancel_message(&error);
                    let normalized = normalize_harness_adapter_error(&error);
                    let content = if cancelled {
                        "SubAgent was cancelled.".to_owned()
                    } else {
                        normalized.message.clone()
                    };

                    if let Some(ref delegation) = metadata.spec.delegation {
                        let mut attempts = metadata.attempts.clone().unwrap_or_default();
                        attempts.push(AgentAttemptMetadata {
                            attempt: delegation.attempt,
                            status: if cancelled {
                                AgentTerminalStatus::Cancelled
                            } else {
                                AgentTerminalStatus::Failed
                            },
                            finished_at: timestamp(),
                            child_session_id: metadata.child_session_id.clone(),
                            error_category: (!cancelled).then_some(normalized.category),
                            error: (!cancelled).then(|| content.clone()),
                        });
                        metadata.attempts = Some(attempts);

                        let can_retry = !cancelled
                            && normalized.category == HarnessAdapterErrorCategory::Transient
                            && delegation.attempt <= delegation.bound.retry_limit;
                        if can_retry {
                            let next_attempt = delegation.attempt + 1;
                            let max_attempts = delegation.bound.retry_limit + 1;
                            metadata.child_session_id = None;
                            if let Some(ref mut del) = metadata.spec.delegation {
                                del.attempt = next_attempt;
                            }
                            metadata.updated_at = timestamp();
                            if let Err(save_err) = self.store.save(metadata) {
                                let result =
                                    self.fail_before_or_during(metadata, cancellation, &save_err);
                                return self.finish(metadata, result);
                            }
                            self.update_active(metadata);
                            self.emit(AgentRuntimeEvent::AgentProgress {
                                run_id: metadata.run_id.clone(),
                                handle: metadata.handle.clone(),
                                parent_session_id: metadata.spec.parent_session_id.clone(),
                                text: format!("retry {next_attempt}/{max_attempts}"),
                            });
                            continue;
                        }
                    }

                    let terminal_status = if cancelled {
                        AgentTerminalStatus::Cancelled
                    } else {
                        AgentTerminalStatus::Failed
                    };
                    metadata.status = terminal_status.as_status();
                    metadata.error = Some(content.clone());
                    metadata.error_category = (!cancelled).then_some(normalized.category);
                    metadata.updated_at = timestamp();

                    let result = AgentTerminalResult {
                        run_id: metadata.run_id.clone(),
                        handle: metadata.handle.clone(),
                        parent_session_id: metadata.spec.parent_session_id.clone(),
                        profile_id: metadata.spec.profile_id.clone(),
                        description: metadata.spec.description.clone(),
                        mode: metadata.spec.mode,
                        status: terminal_status,
                        content,
                        child_session_id: metadata.child_session_id.clone(),
                        usage: metadata.usage.clone(),
                        tool_uses: metadata.tool_uses,
                        delegation: metadata.spec.delegation.clone(),
                        attempts: metadata.attempts.clone(),
                        error_category: metadata.error_category,
                    };
                    return self.finish(metadata, result);
                }
            }
        }
    }

    fn fail_before_or_during(
        &self,
        metadata: &mut AgentMetadata,
        cancellation: &AgentCancellation,
        error: &str,
    ) -> AgentTerminalResult {
        let cancelled = cancellation.is_cancelled() || is_cancel_message(error);
        let normalized = normalize_harness_adapter_error(error);
        let content = if cancelled {
            "SubAgent was cancelled.".to_owned()
        } else {
            normalized.message.clone()
        };
        let status = if cancelled {
            AgentTerminalStatus::Cancelled
        } else {
            AgentTerminalStatus::Failed
        };
        if let Some(ref delegation) = metadata.spec.delegation {
            let mut attempts = metadata.attempts.clone().unwrap_or_default();
            attempts.push(AgentAttemptMetadata {
                attempt: delegation.attempt,
                status,
                finished_at: timestamp(),
                child_session_id: None,
                error_category: (!cancelled).then_some(normalized.category),
                error: (!cancelled).then(|| content.clone()),
            });
            metadata.attempts = Some(attempts);
        }
        metadata.status = status.as_status();
        metadata.error = Some(content.clone());
        metadata.error_category = (!cancelled).then_some(normalized.category);
        metadata.updated_at = timestamp();

        AgentTerminalResult {
            run_id: metadata.run_id.clone(),
            handle: metadata.handle.clone(),
            parent_session_id: metadata.spec.parent_session_id.clone(),
            profile_id: metadata.spec.profile_id.clone(),
            description: metadata.spec.description.clone(),
            mode: metadata.spec.mode,
            status,
            content,
            child_session_id: None,
            usage: None,
            tool_uses: None,
            delegation: metadata.spec.delegation.clone(),
            attempts: metadata.attempts.clone(),
            error_category: metadata.error_category,
        }
    }

    /// Persist terminal metadata and (for non-cancelled background runs) enqueue
    /// into the durable parent inbox. Surfaces any durability failure explicitly
    /// instead of silently reporting success.
    fn finish(
        &self,
        metadata: &mut AgentMetadata,
        mut result: AgentTerminalResult,
    ) -> AgentTerminalResult {
        let mut durability_errors = Vec::new();
        if let Err(err) = self.store.save(metadata) {
            durability_errors.push(err);
        }
        if metadata.spec.mode == AgentExecutionMode::Background
            && result.status != AgentTerminalStatus::Cancelled
            && let Err(err) = self.store.enqueue(metadata, &result)
        {
            durability_errors.push(err);
        }
        if !durability_errors.is_empty() {
            let combined = format!(
                "SubAgent durability error: {}",
                durability_errors.join("; ")
            );
            metadata.status = AgentStatus::Failed;
            metadata.error = Some(combined.clone());
            metadata.error_category = Some(HarnessAdapterErrorCategory::Failed);
            metadata.updated_at = timestamp();
            result.status = AgentTerminalStatus::Failed;
            result.content = combined;
            result.error_category = Some(HarnessAdapterErrorCategory::Failed);
            let _ = self.store.save(metadata);
        }
        self.update_active(metadata);
        self.emit(AgentRuntimeEvent::AgentCompleted {
            result: Box::new(result.clone()),
        });
        result
    }

    fn update_active(&self, metadata: &AgentMetadata) {
        if let Some(entry) = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&metadata.run_id)
        {
            entry.metadata = metadata.clone();
        }
    }

    fn emit(&self, event: AgentRuntimeEvent) {
        if let Some(ref sink) = self.on_event {
            sink(event);
        }
    }
}

fn find_active<'a>(
    active: &'a HashMap<String, ActiveAgent>,
    reference: &str,
    parent_session_id: &str,
    controllable_only: bool,
) -> Option<&'a ActiveAgent> {
    if let Some(direct) = active.get(reference)
        && direct.metadata.spec.parent_session_id == parent_session_id
        && (!controllable_only || direct.metadata.status.is_controllable())
    {
        return Some(direct);
    }
    active.values().find(|entry| {
        entry.metadata.handle == reference
            && entry.metadata.spec.parent_session_id == parent_session_id
            && (!controllable_only || entry.metadata.status.is_controllable())
    })
}

fn find_active_mut<'a>(
    active: &'a mut HashMap<String, ActiveAgent>,
    reference: &str,
    parent_session_id: &str,
    controllable_only: bool,
) -> Option<&'a mut ActiveAgent> {
    let key = find_active(active, reference, parent_session_id, controllable_only)
        .map(|entry| entry.metadata.run_id.clone())?;
    active.get_mut(&key)
}

fn is_cancel_message(error: &str) -> bool {
    error == "SubAgent was cancelled." || error == "SubAgent interrupted."
}
