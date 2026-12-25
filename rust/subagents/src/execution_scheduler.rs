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
        self.scheduler.release_slot();
        if let Some(key) = self.delegation_key.take() {
            self.scheduler.release_delegation(&key);
        }
    }
}

impl Drop for AgentExecutionLease {
    fn drop(&mut self) {
        self.release_inner();
    }
}

/// Enforces global concurrency cap and per-parent Harness delegation serialization.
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
        let mut acquired_delegation: Option<String> = None;
        if let Some(key) = delegation_key {
            self.acquire_delegation(key, cancellation).await?;
            acquired_delegation = Some(key.to_owned());
        }
        if let Err(error) = self.acquire_slot(cancellation).await {
            if let Some(key) = acquired_delegation {
                self.release_delegation(&key);
            }
            return Err(error);
        }
        Ok(AgentExecutionLease {
            scheduler: Arc::clone(self),
            delegation_key: acquired_delegation,
            released: false,
        })
    }

    async fn acquire_slot(&self, cancellation: &AgentCancellation) -> Result<(), String> {
        let (waiter_id, rx) = {
            if cancellation.is_cancelled() {
                return Err("SubAgent was cancelled.".into());
            }
            let mut state = self.state.lock().expect("execution scheduler lock");
            if state.running_count < self.max_concurrent {
                state.running_count += 1;
                return Ok(());
            }
            let id = self.next_waiter_id.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            state.slot_waiters.push_back(Waiter { id, tx });
            (id, rx)
        };

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let removed = {
                    let mut state = self.state.lock().expect("execution scheduler lock");
                    if let Some(pos) = state.slot_waiters.iter().position(|w| w.id == waiter_id) {
                        state.slot_waiters.remove(pos);
                        true
                    } else {
                        false
                    }
                };
                if !removed {
                    // Slot was already transferred to us before cancellation observed;
                    // release it immediately so we never leak concurrency capacity.
                    self.release_slot();
                }
                Err("SubAgent was cancelled.".into())
            }
            res = rx => {
                if cancellation.is_cancelled() {
                    if res.is_ok() {
                        self.release_slot();
                    }
                    return Err("SubAgent was cancelled.".into());
                }
                res.map_err(|_| "SubAgent was cancelled.".to_owned())
            }
        }
    }

    fn release_slot(&self) {
        let mut state = self.state.lock().expect("execution scheduler lock");
        while let Some(waiter) = state.slot_waiters.pop_front() {
            // Keep running_count unchanged while transferring the slot directly
            // to the next active waiter.
            if waiter.tx.send(()).is_ok() {
                return;
            }
        }
        state.running_count = state.running_count.saturating_sub(1);
    }

    async fn acquire_delegation(
        &self,
        key: &str,
        cancellation: &AgentCancellation,
    ) -> Result<(), String> {
        let (waiter_id, rx) = {
            if cancellation.is_cancelled() {
                return Err("SubAgent was cancelled.".into());
            }
            let mut state = self.state.lock().expect("execution scheduler lock");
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
            (id, rx)
        };

        tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                let removed = {
                    let mut state = self.state.lock().expect("execution scheduler lock");
                    if let Some(queue) = state.delegation_waiters.get_mut(key) {
                        if let Some(pos) = queue.iter().position(|w| w.id == waiter_id) {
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
                    }
                };
                if !removed {
                    self.release_delegation(key);
                }
                Err("SubAgent was cancelled.".into())
            }
            res = rx => {
                if cancellation.is_cancelled() {
                    if res.is_ok() {
                        self.release_delegation(key);
                    }
                    return Err("SubAgent was cancelled.".into());
                }
                res.map_err(|_| "SubAgent was cancelled.".to_owned())
            }
        }
    }

    fn release_delegation(&self, key: &str) {
        let mut state = self.state.lock().expect("execution scheduler lock");
        while let Some(waiter) = state
            .delegation_waiters
            .get_mut(key)
            .and_then(VecDeque::pop_front)
        {
            if state
                .delegation_waiters
                .get(key)
                .is_some_and(VecDeque::is_empty)
            {
                state.delegation_waiters.remove(key);
            }
            if waiter.tx.send(()).is_ok() {
                return;
            }
        }
        state.delegation_waiters.remove(key);
        state.delegation_running.remove(key);
    }
}
