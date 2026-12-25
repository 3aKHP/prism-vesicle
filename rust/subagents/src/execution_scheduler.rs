use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use tokio::sync::oneshot;

use crate::types::AgentCancellation;

struct Waiter {
    id: u64,
    tx: oneshot::Sender<()>,
}

struct SchedulerState {
    running_count: usize,
    slot_waiters: VecDeque<Waiter>,
    delegation_running: HashSet<String>,
    delegation_waiters: HashMap<String, VecDeque<Waiter>>,
}

impl SchedulerState {
    fn release_slot(&mut self) {
        while let Some(waiter) = self.slot_waiters.pop_front() {
            // Keep running_count unchanged while transferring the slot directly
            // to the next active waiter.
            if waiter.tx.send(()).is_ok() {
                return;
            }
        }
        self.running_count = self.running_count.saturating_sub(1);
    }

    fn release_delegation(&mut self, key: &str) {
        while let Some(waiter) = self
            .delegation_waiters
            .get_mut(key)
            .and_then(VecDeque::pop_front)
        {
            if self
                .delegation_waiters
                .get(key)
                .is_some_and(VecDeque::is_empty)
            {
                self.delegation_waiters.remove(key);
            }
            if waiter.tx.send(()).is_ok() {
                return;
            }
        }
        self.delegation_waiters.remove(key);
        self.delegation_running.remove(key);
    }
}

/// RAII lease for one concurrent SubAgent execution slot and optional
/// per-parent Harness delegation serialization lock.
pub struct AgentExecutionLease {
    scheduler: Arc<AgentExecutionScheduler>,
    delegation_key: Option<String>,
    released: bool,
}

impl AgentExecutionLease {
    pub fn release(mut self) {
        self.release_inner();
    }

    fn release_inner(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut state = self
            .scheduler
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.release_slot();
        if let Some(key) = self.delegation_key.take() {
            state.release_delegation(&key);
        }
    }
}

impl Drop for AgentExecutionLease {
    fn drop(&mut self) {
        self.release_inner();
    }
}

enum WaiterKind {
    Slot,
    Delegation(String),
}

/// Cancel-safe RAII guard around a pending oneshot waiter.
/// Keeps `rx` alive until `Drop` inspects the queue under the scheduler lock,
/// guaranteeing that if a concurrent `release` already transferred ownership
/// to this waiter, `Drop` releases it back cleanly (zero leaks, zero double-release).
struct WaiterGuard<'a> {
    scheduler: &'a AgentExecutionScheduler,
    waiter_id: u64,
    kind: WaiterKind,
    rx: oneshot::Receiver<()>,
    armed: bool,
}

impl<'a> WaiterGuard<'a> {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self
            .scheduler
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match &self.kind {
            WaiterKind::Slot => {
                if let Some(pos) = state
                    .slot_waiters
                    .iter()
                    .position(|w| w.id == self.waiter_id)
                {
                    state.slot_waiters.remove(pos);
                } else {
                    // `rx` is still alive inside `self`, so `tx.send(())` succeeded
                    // and transferred ownership of the slot to us. Release it now.
                    state.release_slot();
                }
            }
            WaiterKind::Delegation(key) => {
                let removed = if let Some(queue) = state.delegation_waiters.get_mut(key) {
                    if let Some(pos) = queue.iter().position(|w| w.id == self.waiter_id) {
                        queue.remove(pos);
                        if queue.is_empty() {
                            state.delegation_waiters.remove(key);
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if !removed {
                    state.release_delegation(key);
                }
            }
        }
    }
}

/// Releases an already-acquired delegation key if the caller's `acquire` future
/// is cancelled or dropped while waiting for a concurrency slot.
struct DelegationGuard<'a> {
    scheduler: &'a AgentExecutionScheduler,
    key: Option<String>,
}

impl DelegationGuard<'_> {
    fn take(mut self) -> Option<String> {
        self.key.take()
    }
}

impl Drop for DelegationGuard<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let mut state = self
                .scheduler
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.release_delegation(&key);
        }
    }
}

/// Enforces global concurrency cap and per-parent Harness delegation serialization.
/// `acquire` is fully cancel-safe against both `AgentCancellation` and arbitrary
/// future drops (such as `tokio::time::timeout` or `tokio::select!`).
pub struct AgentExecutionScheduler {
    max_concurrent: usize,
    next_waiter_id: AtomicU64,
    state: Mutex<SchedulerState>,
}

impl AgentExecutionScheduler {
    pub fn new(max_concurrent: usize) -> Result<Arc<Self>, String> {
        if max_concurrent < 1 {
            return Err("SubAgent maxConcurrent must be a positive integer.".into());
        }
        Ok(Arc::new(Self {
            max_concurrent,
            next_waiter_id: AtomicU64::new(1),
            state: Mutex::new(SchedulerState {
                running_count: 0,
                slot_waiters: VecDeque::new(),
                delegation_running: HashSet::new(),
                delegation_waiters: HashMap::new(),
            }),
        }))
    }

    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    pub async fn acquire(
        self: &Arc<Self>,
        cancellation: &AgentCancellation,
        delegation_key: Option<&str>,
    ) -> Result<AgentExecutionLease, String> {
        let mut delegation_guard = DelegationGuard {
            scheduler: self,
            key: None,
        };
        if let Some(key) = delegation_key {
            self.acquire_delegation(key, cancellation).await?;
            delegation_guard.key = Some(key.to_owned());
        }
        self.acquire_slot(cancellation).await?;
        let acquired_delegation = delegation_guard.take();
        Ok(AgentExecutionLease {
            scheduler: Arc::clone(self),
            delegation_key: acquired_delegation,
            released: false,
        })
    }

    async fn acquire_slot(&self, cancellation: &AgentCancellation) -> Result<(), String> {
        let mut guard = {
            if cancellation.is_cancelled() {
                return Err("SubAgent was cancelled.".into());
            }
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.running_count < self.max_concurrent {
                state.running_count += 1;
                return Ok(());
            }
            let id = self.next_waiter_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            state.slot_waiters.push_back(Waiter { id, tx });
            WaiterGuard {
                scheduler: self,
                waiter_id: id,
                kind: WaiterKind::Slot,
                rx,
                armed: true,
            }
        };

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                // Dropping `guard` cleans up the waiter or releases any transferred slot.
                Err("SubAgent was cancelled.".into())
            }
            res = &mut guard.rx => {
                if cancellation.is_cancelled() || res.is_err() {
                    return Err("SubAgent was cancelled.".into());
                }
                guard.disarm();
                Ok(())
            }
        }
    }

    async fn acquire_delegation(
        &self,
        key: &str,
        cancellation: &AgentCancellation,
    ) -> Result<(), String> {
        let mut guard = {
            if cancellation.is_cancelled() {
                return Err("SubAgent was cancelled.".into());
            }
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !state.delegation_running.contains(key) {
                state.delegation_running.insert(key.to_owned());
                return Ok(());
            }
            let id = self.next_waiter_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            state
                .delegation_waiters
                .entry(key.to_owned())
                .or_default()
                .push_back(Waiter { id, tx });
            WaiterGuard {
                scheduler: self,
                waiter_id: id,
                kind: WaiterKind::Delegation(key.to_owned()),
                rx,
                armed: true,
            }
        };

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                Err("SubAgent was cancelled.".into())
            }
            res = &mut guard.rx => {
                if cancellation.is_cancelled() || res.is_err() {
                    return Err("SubAgent was cancelled.".into());
                }
                guard.disarm();
                Ok(())
            }
        }
    }
}
