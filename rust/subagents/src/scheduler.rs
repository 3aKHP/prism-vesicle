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
            let mut scheduled = self.scheduled.lock().expect("agent scheduler lock");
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
        loop {
            let result = self.drain_after_delay(&parent_session_id).await;
            let mut scheduled = self.scheduled.lock().expect("agent scheduler lock");
            let entry = scheduled
                .get_mut(&parent_session_id)
                .expect("active delivery");
            if result.is_ok() && std::mem::take(&mut entry.rerun) {
                continue;
            }
            entry.result.send_replace(Some(result));
            scheduled.remove(&parent_session_id);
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
        let mut terminal_entries = self
            .store
            .list_inbox(parent_session_id, Some(AgentInboxState::Pending))
            .map_err(AgentDeliveryError::Failed)?;
        terminal_entries.extend(
            self.store
                .list_inbox(parent_session_id, Some(AgentInboxState::Delivered))
                .map_err(AgentDeliveryError::Failed)?,
        );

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

/// Idempotently persist a `<subagent-results>` delivery record into the parent
/// session before starting a continuation turn. If a previous crash already
/// persisted a `subagent-results` record covering the exact `inboxIds`, reuses
/// its UUID instead of appending a duplicate record (exactly-once delivery).
pub fn persist_agent_results_packet(
    root: &Path,
    parent_session_id: &str,
    entries: &[AgentInboxEntry],
) -> Result<(String, String), SessionError> {
    let packet = render_agent_result_packet(entries);
    let inbox_ids: Vec<String> = entries.iter().map(|entry| entry.inbox_id.clone()).collect();
    if let Some(existing_uuid) =
        find_persisted_agent_results_uuid(root, parent_session_id, &inbox_ids)?
    {
        return Ok((existing_uuid, packet));
    }
    let session = SessionStore::create(root, parent_session_id)?;
    let record = session.append(json!({
        "role": "user",
        "content": packet,
        "metadata": {
            "kind": "subagent-results",
            "inboxIds": inbox_ids,
        },
    }))?;
    let uuid = record["uuid"]
        .as_str()
        .ok_or_else(|| SessionError::new("session.invalid_record", "Missing record UUID."))?
        .to_owned();
    Ok((uuid, packet))
}

fn find_persisted_agent_results_uuid(
    root: &Path,
    parent_session_id: &str,
    inbox_ids: &[String],
) -> Result<Option<String>, SessionError> {
    let snapshot = match load_session_snapshot(root, parent_session_id, SnapshotOptions::default())
    {
        Ok(snapshot) => snapshot,
        Err(error) if error.code == "session.not_found" => return Ok(None),
        Err(error) => return Err(error),
    };
    let expected: HashSet<&str> = inbox_ids.iter().map(String::as_str).collect();
    let Some(records) = snapshot["records"].as_array() else {
        return Ok(None);
    };
    for record in records.iter().rev() {
        if record["metadata"]["kind"] != "subagent-results" {
            continue;
        }
        let Some(ids) = record["metadata"]["inboxIds"].as_array() else {
            continue;
        };
        let found: HashSet<&str> = ids.iter().filter_map(Value::as_str).collect();
        if !found.is_empty() && found == expected {
            return Ok(record["uuid"].as_str().map(str::to_owned));
        }
    }
    Ok(None)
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
