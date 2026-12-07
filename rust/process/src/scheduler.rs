use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::{
    sync::{broadcast::error::RecvError, watch},
    task::JoinSet,
    time,
};

use crate::{
    delivery::render_background_process_notifications,
    manager::{BackgroundProcessState, ProcessManager},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProcessDeliveryError {
    Deferred(ProcessDeliveryDeferred),
    Failed(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessDeliveryDeferred;

pub type DeliveryResult = Result<(), ProcessDeliveryError>;
pub type Delivery = Pin<Box<dyn Future<Output = DeliveryResult> + Send>>;
type Deliver = dyn Fn(String, Vec<BackgroundProcessState>, String) -> Delivery + Send + Sync;
type ParentIdle = dyn Fn(&str) -> bool + Send + Sync;

struct Scheduled {
    rerun: bool,
    result: watch::Sender<Option<DeliveryResult>>,
}

/// The host invokes notify on completion and when a busy parent becomes idle.
pub struct ProcessCompletionScheduler {
    manager: Arc<ProcessManager>,
    debounce: Duration,
    is_idle: Box<ParentIdle>,
    deliver: Box<Deliver>,
    scheduled: Mutex<HashMap<String, Scheduled>>,
}

impl ProcessCompletionScheduler {
    pub fn new(
        manager: Arc<ProcessManager>,
        debounce: Option<Duration>,
        is_idle: impl Fn(&str) -> bool + Send + Sync + 'static,
        deliver: impl Fn(String, Vec<BackgroundProcessState>, String) -> Delivery
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            manager,
            debounce: debounce.unwrap_or(Duration::from_millis(30)),
            is_idle: Box::new(is_idle),
            deliver: Box::new(deliver),
            scheduled: Mutex::default(),
        })
    }

    /// Subscribe before scanning disk-backed work so completions during startup
    /// are queued. A lagged receiver rebuilds the queue from pending tasks.
    pub async fn run(self: &Arc<Self>) -> DeliveryResult {
        let mut completions = self.manager.subscribe_completions();
        let mut jobs = JoinSet::new();
        let schedule = |jobs: &mut JoinSet<DeliveryResult>, parent: String| {
            let scheduler = Arc::clone(self);
            jobs.spawn(async move { scheduler.notify(&parent).await });
        };
        for parent in self.manager.pending_parent_sessions() {
            schedule(&mut jobs, parent);
        }
        loop {
            tokio::select! {
                update = completions.recv() => match update {
                    Ok(parent) => schedule(&mut jobs, parent),
                    Err(RecvError::Lagged(_)) => {
                        for parent in self.manager.pending_parent_sessions() {
                            schedule(&mut jobs, parent);
                        }
                    }
                    Err(RecvError::Closed) => return Ok(()),
                },
                Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                    result.map_err(|error| ProcessDeliveryError::Failed(error.to_string()))??;
                }
            }
        }
    }

    pub async fn notify(self: &Arc<Self>, parent: &str) -> DeliveryResult {
        let mut updates = {
            let mut scheduled = self.scheduled.lock().expect("scheduled deliveries");
            if let Some(current) = scheduled.get_mut(parent) {
                current.rerun = true;
                current.result.subscribe()
            } else {
                let (result, updates) = watch::channel(None);
                scheduled.insert(
                    parent.into(),
                    Scheduled {
                        rerun: false,
                        result,
                    },
                );
                tokio::spawn(Arc::clone(self).drain(parent.into()));
                updates
            }
        };
        updates
            .wait_for(Option::is_some)
            .await
            .expect("delivery publishes outcome")
            .as_ref()
            .expect("delivery result")
            .clone()
    }

    async fn drain(self: Arc<Self>, parent: String) {
        loop {
            let result = self.deliver_after_delay(&parent).await;
            let mut scheduled = self.scheduled.lock().expect("scheduled deliveries");
            let entry = scheduled.get_mut(&parent).expect("active delivery");
            if result.is_ok() && std::mem::take(&mut entry.rerun) {
                continue;
            }
            entry.result.send_replace(Some(result));
            scheduled.remove(&parent);
            return;
        }
    }

    async fn deliver_after_delay(&self, parent: &str) -> DeliveryResult {
        time::sleep(self.debounce).await;
        if !(self.is_idle)(parent) {
            return Ok(());
        }
        let tasks = self.manager.collect_notifications(parent);
        if tasks.is_empty() {
            return Ok(());
        }
        let packet = render_background_process_notifications(&tasks);
        match (self.deliver)(parent.into(), tasks, packet).await {
            Err(ProcessDeliveryError::Deferred(_)) => Ok(()),
            result => result,
        }
    }
}
