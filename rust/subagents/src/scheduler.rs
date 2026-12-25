use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{sync::watch, time};
use vesicle_session::{SessionError, SessionStore, SnapshotOptions, load_session_snapshot};

use crate::{
    store::AgentStore,
    types::{AgentInboxEntry, AgentInboxState, AgentTerminalStatus},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentDeliveryError {
    Deferred,
    Failed(String),
}

pub type AgentDeliveryResult = Result<(), AgentDeliveryError>;
pub type AgentDeliveryFuture = Pin<Box<dyn Future<Output = AgentDeliveryResult> + Send>>;
type DeliverFn = dyn Fn(String, Vec<AgentInboxEntry>, String) -> AgentDeliveryFuture + Send + Sync;
type ParentIdleFn = dyn Fn(&str) -> bool + Send + Sync;

struct Scheduled {
    rerun: bool,
    result: watch::Sender<Option<AgentDeliveryResult>>,
}

/// Ensures `scheduled` entry is always removed and waiters woken even if the
/// delivery callback panics and unwinds.
struct DrainGuard {
    scheduler: Arc<AgentContinuationScheduler>,
    parent_session_id: String,
    disarmed: bool,
}

impl DrainGuard {
    fn complete(mut self, result: AgentDeliveryResult) {
        self.disarmed = true;
        let mut scheduled = self
            .scheduler
            .scheduled
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = scheduled.remove(&self.parent_session_id) {
            entry.result.send_replace(Some(result));
        }
    }
}

impl Drop for DrainGuard {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let mut scheduled = self
            .scheduler
            .scheduled
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = scheduled.remove(&self.parent_session_id) {
            entry
                .result
                .send_replace(Some(Err(AgentDeliveryError::Failed(
                    "Agent delivery task panicked.".into(),
                ))));
        }
    }
}

/// Delivers terminal background SubAgent results to an idle parent session.
/// Coalesces pending + delivered entries into one `<subagent-results>` packet,
/// respects the parent idle gate, preserves overlapping completions via the
/// rerun edge, and transitions inbox entries `pending -> delivered -> acknowledged`.
pub struct AgentContinuationScheduler {
    store: AgentStore,
    debounce: Duration,
    is_parent_idle: Box<ParentIdleFn>,
    deliver: Box<DeliverFn>,
    scheduled: Mutex<HashMap<String, Scheduled>>,
}

impl AgentContinuationScheduler {
    pub fn new(
        store: AgentStore,
        debounce: Option<Duration>,
        is_parent_idle: impl Fn(&str) -> bool + Send + Sync + 'static,
        deliver: impl Fn(String, Vec<AgentInboxEntry>, String) -> AgentDeliveryFuture
        + Send
        + Sync
        + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            debounce: debounce.unwrap_or(Duration::from_millis(30)),
            is_parent_idle: Box::new(is_parent_idle),
            deliver: Box::new(deliver),
            scheduled: Mutex::default(),
        })
    }

    pub async fn notify(self: &Arc<Self>, parent_session_id: &str) -> AgentDeliveryResult {
        let mut updates = {
            let mut scheduled = self.scheduled.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(current) = scheduled.get_mut(parent_session_id) {
                current.rerun = true;
                current.result.subscribe()
            } else {
                let (result, updates) = watch::channel(None);
                scheduled.insert(
                    parent_session_id.to_owned(),
                    Scheduled {
                        rerun: false,
                        result,
                    },
                );
                tokio::spawn(Arc::clone(self).drain(parent_session_id.to_owned()));
                updates
            }
        };
        updates
            .wait_for(Option::is_some)
            .await
            .map_err(|_| AgentDeliveryError::Failed("Agent delivery task dropped.".into()))?
            .as_ref()
            .expect("delivery outcome")
            .clone()
    }

    async fn drain(self: Arc<Self>, parent_session_id: String) {
        let guard = DrainGuard {
            scheduler: Arc::clone(&self),
            parent_session_id: parent_session_id.clone(),
            disarmed: false,
        };
        loop {
            let result = self.drain_after_delay(&parent_session_id).await;
            let should_rerun = {
                let mut scheduled = self.scheduled.lock().unwrap_or_else(|e| e.into_inner());
                scheduled
                    .get_mut(&parent_session_id)
                    .is_some_and(|entry| result.is_ok() && std::mem::take(&mut entry.rerun))
            };
            if should_rerun {
                continue;
            }
            guard.complete(result);
            return;
        }
    }

    async fn drain_after_delay(&self, parent_session_id: &str) -> AgentDeliveryResult {
        if !self.debounce.is_zero() {
            time::sleep(self.debounce).await;
        }
        if !(self.is_parent_idle)(parent_session_id) {
            return Ok(());
        }

        // Read inbox once and partition Pending before Delivered.
        let all = self
            .store
            .list_inbox(parent_session_id, None)
            .map_err(AgentDeliveryError::Failed)?;
        let mut pending = Vec::new();
        let mut delivered = Vec::new();
        for entry in all {
            match entry.state {
                AgentInboxState::Pending => pending.push(entry),
                AgentInboxState::Delivered => delivered.push(entry),
                AgentInboxState::Acknowledged => {}
            }
        }
        pending.extend(delivered);
        let terminal_entries = pending;

        // Legacy cancelled entries carry no result to integrate; acknowledge
        // them silently without waking the parent session.
        let cancelled_ids: Vec<String> = terminal_entries
            .iter()
            .filter(|entry| entry.status == AgentTerminalStatus::Cancelled)
            .map(|entry| entry.inbox_id.clone())
            .collect();
        if !cancelled_ids.is_empty() {
            self.store
                .mark_inbox(
                    parent_session_id,
                    &cancelled_ids,
                    AgentInboxState::Acknowledged,
                )
                .map_err(AgentDeliveryError::Failed)?;
        }

        let entries: Vec<AgentInboxEntry> = terminal_entries
            .into_iter()
            .filter(|entry| entry.status != AgentTerminalStatus::Cancelled)
            .collect();
        if entries.is_empty() {
            return Ok(());
        }

        let ids: Vec<String> = entries.iter().map(|entry| entry.inbox_id.clone()).collect();
        let pending_ids: Vec<String> = entries
            .iter()
            .filter(|entry| entry.state == AgentInboxState::Pending)
            .map(|entry| entry.inbox_id.clone())
            .collect();
        if !pending_ids.is_empty() {
            self.store
                .mark_inbox(parent_session_id, &pending_ids, AgentInboxState::Delivered)
                .map_err(AgentDeliveryError::Failed)?;
        }

        let packet = render_agent_result_packet(&entries);
        match (self.deliver)(parent_session_id.to_owned(), entries, packet).await {
            Ok(()) => {
                self.store
                    .mark_inbox(parent_session_id, &ids, AgentInboxState::Acknowledged)
                    .map_err(AgentDeliveryError::Failed)?;
                Ok(())
            }
            Err(AgentDeliveryError::Deferred) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Format background SubAgent terminal results into the host-owned XML envelope,
/// visually and structurally distinct from user instructions.
pub fn render_agent_result_packet(entries: &[AgentInboxEntry]) -> String {
    let mut out = String::from(
        "<subagent-results>\nThe following background SubAgents have reached terminal states. Integrate their results into the active work. Do not claim results from agents that are not listed here.\n",
    );
    for entry in entries {
        let _ = writeln!(
            out,
            "  <agent id=\"{}\" profile=\"{}\" status=\"{}\">",
            escape_attribute(&entry.handle),
            escape_attribute(&entry.profile_id),
            entry.status.as_str(),
        );
        let _ = writeln!(
            out,
            "    <description>{}</description>",
            escape_text(&entry.description)
        );
        let _ = writeln!(out, "    <result>{}</result>", escape_text(&entry.content));
        out.push_str("  </agent>\n");
    }
    out.push_str("</subagent-results>");
    out
}

#[derive(Default)]
struct PersistedCoverage {
    covered_inbox_ids: HashSet<String>,
    exact_record_uuid: Option<String>,
    latest_covering_uuid: Option<String>,
}

/// Idempotently persist a `<subagent-results>` delivery record into the parent
/// session before starting a continuation turn.
///
/// Tracks per-`inboxId` coverage across `role == "user"` `subagent-results`
/// records:
/// - If an existing record covers the exact sorted batch, reuses its UUID.
/// - If a crash occurred after persisting `[inbox_a]` and the batch regrew to
///   `[inbox_b, inbox_a]`, persists ONLY the uncovered entries (`[inbox_b]`) so
///   `inbox_a` is never duplicated.
/// - If all entries are already covered by prior persisted records, reuses the
///   latest covering record UUID without appending any duplicate record.
pub fn persist_agent_results_packet(
    root: &Path,
    parent_session_id: &str,
    entries: &[AgentInboxEntry],
) -> Result<(String, String), SessionError> {
    let mut sorted_batch: Vec<String> =
        entries.iter().map(|entry| entry.inbox_id.clone()).collect();
    sorted_batch.sort_unstable();
    sorted_batch.dedup();

    let coverage = find_persisted_agent_results(root, parent_session_id, &sorted_batch)?;
    if let Some(existing_uuid) = coverage.exact_record_uuid {
        return Ok((existing_uuid, render_agent_result_packet(entries)));
    }

    let uncovered: Vec<AgentInboxEntry> = entries
        .iter()
        .filter(|entry| !coverage.covered_inbox_ids.contains(&entry.inbox_id))
        .cloned()
        .collect();
    if uncovered.is_empty()
        && let Some(uuid) = coverage.latest_covering_uuid
    {
        return Ok((uuid, render_agent_result_packet(entries)));
    }

    let mut uncovered_ids: Vec<String> = uncovered
        .iter()
        .map(|entry| entry.inbox_id.clone())
        .collect();
    uncovered_ids.sort_unstable();
    uncovered_ids.dedup();
    let packet = render_agent_result_packet(&uncovered);

    let session = SessionStore::create(root, parent_session_id)?;
    let record = session.append(json!({
        "role": "user",
        "content": packet,
        "metadata": {
            "kind": "subagent-results",
            "inboxIds": uncovered_ids,
        },
    }))?;
    let uuid = record["uuid"]
        .as_str()
        .ok_or_else(|| SessionError::new("session.invalid_record", "Missing record UUID."))?
        .to_owned();
    Ok((uuid, packet))
}

fn find_persisted_agent_results(
    root: &Path,
    parent_session_id: &str,
    sorted_batch: &[String],
) -> Result<PersistedCoverage, SessionError> {
    let snapshot = match load_session_snapshot(root, parent_session_id, SnapshotOptions::default())
    {
        Ok(snapshot) => snapshot,
        Err(error) if error.code == "session.not_found" => return Ok(PersistedCoverage::default()),
        Err(error) => return Err(error),
    };
    let Some(records) = snapshot["records"].as_array() else {
        return Ok(PersistedCoverage::default());
    };
    let mut result = PersistedCoverage::default();
    for record in records {
        if record["role"] != "user" || record["metadata"]["kind"] != "subagent-results" {
            continue;
        }
        let Some(ids_raw) = record["metadata"]["inboxIds"].as_array() else {
            continue;
        };
        let Some(uuid) = record["uuid"].as_str() else {
            continue;
        };
        let mut ids: Vec<String> = ids_raw
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        for id in &ids {
            if sorted_batch.binary_search(id).is_ok() {
                result.covered_inbox_ids.insert(id.clone());
                result.latest_covering_uuid = Some(uuid.to_owned());
            }
        }
        ids.sort_unstable();
        ids.dedup();
        if !ids.is_empty() && ids == sorted_batch {
            result.exact_record_uuid = Some(uuid.to_owned());
        }
    }
    Ok(result)
}

pub fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn escape_attribute(value: &str) -> String {
    escape_text(value).replace('"', "&quot;")
}
