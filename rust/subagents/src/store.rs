use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use vesicle_permissions::{new_uuid, timestamp};
use vesicle_session::{SessionStore, load_session_records};
use vesicle_tools::guarded_fs::Directory;

use crate::{
    driver::{HarnessAdapterErrorCategory, HarnessDelegationDecision, HarnessDelegationFailedRun},
    types::{
        AgentAttemptMetadata, AgentExecutionMode, AgentInboxEntry, AgentInboxState, AgentMetadata,
        AgentStatus, AgentTerminalResult, AgentTerminalStatus,
    },
};

pub const INTERRUPTED_ERROR: &str = "Vesicle exited before the SubAgent reached a terminal state.";

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum InboxEvent {
    Enqueued {
        ts: String,
        entry: Value,
    },
    State {
        ts: String,
        #[serde(rename = "inboxId")]
        inbox_id: String,
        state: AgentInboxState,
    },
}

/// Durable on-disk store for SubAgent metadata and per-parent completion inboxes.
/// Layout: `<root>/.vesicle/subagents/<runId>.json` and
/// `<root>/.vesicle/subagents/inbox/<sha256(parentSessionId)>.jsonl`.
#[derive(Clone, Debug)]
pub struct AgentStore {
    root_dir: PathBuf,
    directory: PathBuf,
    inbox_directory: PathBuf,
}

impl AgentStore {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        let root_dir = root_dir.into();
        let directory = root_dir.join(".vesicle").join("subagents");
        let inbox_directory = directory.join("inbox");
        Self {
            root_dir,
            directory,
            inbox_directory,
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn inbox_directory(&self) -> &Path {
        &self.inbox_directory
    }

    pub fn save(&self, metadata: &AgentMetadata) -> Result<(), String> {
        safe_id(&metadata.run_id, "agent run id")?;
        fs::create_dir_all(&self.directory)
            .map_err(|error| format!("Cannot create subagents directory: {error}"))?;
        let mut payload = serde_json::to_string_pretty(metadata)
            .map_err(|error| format!("Cannot serialize SubAgent metadata: {error}"))?;
        payload.push('\n');
        let dir = Directory::open(&self.directory)
            .map_err(|error| format!("Cannot open subagents directory: {error}"))?;
        dir.write_regular(
            &format!("{}.json", metadata.run_id),
            payload.as_bytes(),
            Some(0o600),
        )
        .map_err(|error| format!("Cannot publish SubAgent metadata: {error}"))
    }

    pub fn load(&self, run_id: &str) -> Result<Option<AgentMetadata>, String> {
        let path = self.metadata_path(run_id)?;
        let source = match fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("Cannot read SubAgent metadata {run_id}: {error}")),
        };
        parse_metadata(&source, run_id).map(Some)
    }

    pub fn list_by_parent(&self, parent_session_id: &str) -> Result<Vec<AgentMetadata>, String> {
        let mut agents = Vec::new();
        for run_id in self.list_run_ids()? {
            if let Some(agent) = self.load(&run_id)?
                && agent.spec.parent_session_id == parent_session_id
            {
                agents.push(agent);
            }
        }
        agents.sort_by(|left, right| left.created_at.cmp(&right.created_at));
        Ok(agents)
    }

    pub fn resolve_reference(
        &self,
        parent_session_id: &str,
        reference: &str,
    ) -> Result<Option<AgentMetadata>, String> {
        let matches: Vec<AgentMetadata> = self
            .list_by_parent(parent_session_id)?
            .into_iter()
            .filter(|agent| agent.run_id == reference || agent.handle == reference)
            .collect();
        if matches.len() > 1 {
            return Err(format!("Ambiguous SubAgent reference: {reference}."));
        }
        Ok(matches.into_iter().next())
    }

    pub fn next_handle_ordinal(
        &self,
        parent_session_id: &str,
        profile_id: &str,
    ) -> Result<u64, String> {
        let prefix = format!("{profile_id}-");
        let mut maximum = 0u64;
        for agent in self.list_by_parent(parent_session_id)? {
            let Some(suffix) = agent.handle.strip_prefix(&prefix) else {
                continue;
            };
            if is_positive_ordinal(suffix)
                && let Ok(ordinal) = suffix.parse::<u64>()
            {
                maximum = maximum.max(ordinal);
            }
        }
        Ok(maximum + 1)
    }

    /// Reconcile in-flight or partially recovered SubAgents after a restart.
    /// In-flight runs transition explicitly to failed with `INTERRUPTED_ERROR`
    /// and `recoveryComplete: true` rather than being auto-resumed; missing
    /// background inbox entries or foreground tool results are repaired idempotently.
    pub fn recover_interrupted(&self) -> Result<Vec<AgentMetadata>, String> {
        let mut recovered = Vec::new();
        for run_id in self.list_run_ids()? {
            let Some(agent) = self.load(&run_id)? else {
                continue;
            };
            let interrupted = matches!(agent.status, AgentStatus::Created | AgentStatus::Running);
            let incomplete_recovery = agent.status == AgentStatus::Failed
                && agent.error.as_deref() == Some(INTERRUPTED_ERROR)
                && agent.recovery_complete != Some(true);
            let already_terminal = agent.status.as_terminal().is_some();
            if !interrupted && !incomplete_recovery && !already_terminal {
                continue;
            }

            let next = if interrupted || incomplete_recovery {
                let mut updated = agent.clone();
                if let Some(ref delegation) = agent.spec.delegation {
                    let already_recorded = agent
                        .attempts
                        .as_ref()
                        .is_some_and(|list| list.iter().any(|a| a.attempt == delegation.attempt));
                    if !already_recorded {
                        let mut attempts = agent.attempts.clone().unwrap_or_default();
                        attempts.push(AgentAttemptMetadata {
                            attempt: delegation.attempt,
                            status: AgentTerminalStatus::Failed,
                            finished_at: timestamp(),
                            child_session_id: agent.child_session_id.clone(),
                            error_category: Some(HarnessAdapterErrorCategory::Failed),
                            error: Some(INTERRUPTED_ERROR.to_owned()),
                        });
                        updated.attempts = Some(attempts);
                    }
                    updated.error_category = Some(HarnessAdapterErrorCategory::Failed);
                }
                updated.status = AgentStatus::Failed;
                updated.error = Some(INTERRUPTED_ERROR.to_owned());
                updated.recovery_complete = Some(true);
                updated.updated_at = timestamp();
                updated
            } else {
                agent
            };

            let result = terminal_result_from_metadata(&next)?;
            let mut repaired = false;
            if next.spec.mode == AgentExecutionMode::Background {
                if result.status != AgentTerminalStatus::Cancelled {
                    let existing = self
                        .list_inbox(&next.spec.parent_session_id, None)?
                        .iter()
                        .any(|entry| entry.run_id == next.run_id);
                    if !existing {
                        self.enqueue(&next, &result)?;
                        repaired = true;
                    }
                }
            } else {
                repaired = self.append_recovered_foreground_result(&next, &result)?;
            }

            if interrupted || incomplete_recovery {
                self.save(&next)?;
            }
            if interrupted || incomplete_recovery || repaired {
                recovered.push(next);
            }
        }
        Ok(recovered)
    }

    pub fn enqueue(
        &self,
        agent: &AgentMetadata,
        result: &AgentTerminalResult,
    ) -> Result<AgentInboxEntry, String> {
        let created_at = timestamp();
        let inbox_id = format!("inbox_{}", new_uuid().map_err(|error| error.to_string())?);
        let entry = AgentInboxEntry {
            inbox_id,
            parent_session_id: agent.spec.parent_session_id.clone(),
            run_id: agent.run_id.clone(),
            handle: agent.handle.clone(),
            profile_id: agent.spec.profile_id.clone(),
            description: agent.spec.description.clone(),
            status: result.status,
            content: result.content.clone(),
            child_session_id: result.child_session_id.clone(),
            usage: result.usage.clone(),
            tool_uses: result.tool_uses,
            delegation: result.delegation.clone(),
            attempts: result.attempts.clone(),
            error_category: result.error_category,
            created_at: created_at.clone(),
            state: AgentInboxState::Pending,
            delivered_at: None,
            acknowledged_at: None,
        };
        let entry_value = serde_json::to_value(&entry)
            .map_err(|error| format!("Cannot serialize inbox entry: {error}"))?;
        self.append_inbox_event(
            &agent.spec.parent_session_id,
            &InboxEvent::Enqueued {
                ts: created_at,
                entry: entry_value,
            },
        )?;
        Ok(entry)
    }

    pub fn list_inbox(
        &self,
        parent_session_id: &str,
        state: Option<AgentInboxState>,
    ) -> Result<Vec<AgentInboxEntry>, String> {
        let mut file = match File::open(self.inbox_path(parent_session_id)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("Cannot read SubAgent inbox: {error}")),
        };
        file.lock_shared()
            .map_err(|error| format!("Cannot lock SubAgent inbox for reading: {error}"))?;
        let mut source = String::new();
        let read_result = file.read_to_string(&mut source);
        let _ = file.unlock();
        read_result.map_err(|error| format!("Cannot read SubAgent inbox: {error}"))?;
        let mut order: Vec<String> = Vec::new();
        let mut entries: BTreeMap<String, AgentInboxEntry> = BTreeMap::new();
        for line in source.lines().filter(|line| !line.trim().is_empty()) {
            let event: InboxEvent = serde_json::from_str(line)
                .map_err(|error| format!("Invalid SubAgent inbox record: {error}"))?;
            match event {
                InboxEvent::Enqueued { entry, .. } => {
                    let normalized = normalize_inbox_entry(entry)?;
                    if !entries.contains_key(&normalized.inbox_id) {
                        order.push(normalized.inbox_id.clone());
                    }
                    entries.insert(normalized.inbox_id.clone(), normalized);
                }
                InboxEvent::State {
                    ts,
                    inbox_id,
                    state: next_state,
                } => {
                    if let Some(current) = entries.get_mut(&inbox_id) {
                        current.state = next_state;
                        match next_state {
                            AgentInboxState::Delivered => current.delivered_at = Some(ts),
                            AgentInboxState::Acknowledged => current.acknowledged_at = Some(ts),
                            AgentInboxState::Pending => {}
                        }
                    }
                }
            }
        }
        Ok(order
            .into_iter()
            .filter_map(|id| entries.remove(&id))
            .filter(|entry| state.is_none_or(|expected| entry.state == expected))
            .collect())
    }

    pub fn mark_inbox(
        &self,
        parent_session_id: &str,
        inbox_ids: &[String],
        state: AgentInboxState,
    ) -> Result<(), String> {
        if state == AgentInboxState::Pending {
            return Err("Cannot transition inbox entries back to pending.".into());
        }
        let now = timestamp();
        let mut seen = HashSet::new();
        for inbox_id in inbox_ids {
            if !seen.insert(inbox_id.as_str()) {
                continue;
            }
            self.append_inbox_event(
                parent_session_id,
                &InboxEvent::State {
                    ts: now.clone(),
                    inbox_id: inbox_id.clone(),
                    state,
                },
            )?;
        }
        Ok(())
    }

    pub fn acknowledge_agent_result(
        &self,
        parent_session_id: &str,
        run_id: &str,
    ) -> Result<(), String> {
        let ids: Vec<String> = self
            .list_inbox(parent_session_id, None)?
            .into_iter()
            .filter(|entry| entry.run_id == run_id && entry.state != AgentInboxState::Acknowledged)
            .map(|entry| entry.inbox_id)
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        self.mark_inbox(parent_session_id, &ids, AgentInboxState::Acknowledged)
    }

    fn append_recovered_foreground_result(
        &self,
        agent: &AgentMetadata,
        result: &AgentTerminalResult,
    ) -> Result<bool, String> {
        let records = match load_session_records(&self.root_dir, &agent.spec.parent_session_id) {
            Ok(records) => records,
            Err(error) if error.code == "session.not_found" => Vec::new(),
            Err(error) => return Err(error.to_string()),
        };
        let existing = records.iter().any(|record| {
            record["role"] == "tool"
                && record["metadata"]["toolCallId"].as_str()
                    == Some(agent.spec.parent_tool_call_id.as_str())
        });
        if existing {
            return Ok(false);
        }

        let session = SessionStore::create(&self.root_dir, &agent.spec.parent_session_id)
            .map_err(|error| error.to_string())?;
        let mut public_result = Map::new();
        public_result.insert("agent_id".into(), json!(result.handle));
        public_result.insert("profileId".into(), json!(result.profile_id));
        public_result.insert("description".into(), json!(result.description));
        public_result.insert("mode".into(), json!(result.mode));
        public_result.insert("status".into(), json!(result.status));
        public_result.insert("content".into(), json!(result.content));
        if let Some(ref delegation) = result.delegation {
            public_result.insert("delegation".into(), json!(delegation));
        }
        if let Some(ref attempts) = result.attempts {
            public_result.insert("attempts".into(), json!(attempts));
        }
        if let Some(category) = result.error_category {
            public_result.insert("errorCategory".into(), json!(category));
        }

        let ok = result.status == AgentTerminalStatus::Completed;
        let content = serde_json::to_string(&json!({
            "ok": ok,
            "result": serde_json::to_string(&Value::Object(public_result))
                .map_err(|error| error.to_string())?,
        }))
        .map_err(|error| error.to_string())?;

        let mut agent_event = Map::new();
        agent_event.insert("kind".into(), json!("subagent"));
        agent_event.insert("handle".into(), json!(result.handle));
        agent_event.insert("profileId".into(), json!(result.profile_id));
        agent_event.insert("mode".into(), json!(result.mode));
        agent_event.insert("status".into(), json!(result.status));
        if let Some(ref delegation) = result.delegation {
            agent_event.insert("delegation".into(), json!(delegation));
        }
        if let Some(ref attempts) = result.attempts {
            agent_event.insert("attempts".into(), json!(attempts));
        }
        if let Some(category) = result.error_category {
            agent_event.insert("errorCategory".into(), json!(category));
        }

        let mut metadata = Map::new();
        metadata.insert("kind".into(), json!("subagent-result"));
        metadata.insert("name".into(), json!("spawn_agent"));
        metadata.insert("ok".into(), json!(ok));
        metadata.insert("toolCallId".into(), json!(agent.spec.parent_tool_call_id));
        metadata.insert("agentEvent".into(), Value::Object(agent_event));
        if let Some(decision) = recovered_delegation_decision(agent, result) {
            metadata.insert("delegationDecision".into(), json!(decision));
        }

        session
            .append(json!({
                "role": "tool",
                "content": content,
                "metadata": Value::Object(metadata),
            }))
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    fn list_run_ids(&self) -> Result<Vec<String>, String> {
        let entries = match fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("Cannot read subagents directory: {error}")),
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| format!("Cannot read subagents entry: {error}"))?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Some(run_id) = name.strip_suffix(".json") {
                ids.push(run_id.to_owned());
            }
        }
        ids.sort();
        Ok(ids)
    }

    fn metadata_path(&self, run_id: &str) -> Result<PathBuf, String> {
        safe_id(run_id, "agent run id")?;
        Ok(self.directory.join(format!("{run_id}.json")))
    }

    fn inbox_path(&self, parent_session_id: &str) -> PathBuf {
        let digest = Sha256::digest(parent_session_id.as_bytes());
        let mut hash = String::with_capacity(64);
        for byte in digest {
            use std::fmt::Write;
            let _ = write!(&mut hash, "{byte:02x}");
        }
        self.inbox_directory.join(format!("{hash}.jsonl"))
    }

    fn append_inbox_event(
        &self,
        parent_session_id: &str,
        event: &InboxEvent,
    ) -> Result<(), String> {
        fs::create_dir_all(&self.inbox_directory)
            .map_err(|error| format!("Cannot create subagent inbox directory: {error}"))?;
        let mut line = serde_json::to_string(event)
            .map_err(|error| format!("Cannot serialize inbox event: {error}"))?;
        line.push('\n');
        let path = self.inbox_path(parent_session_id);
        let existed = path.exists();
        let mut file = OpenOptions::new()
            .read(true)
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("Cannot open subagent inbox: {error}"))?;
        file.lock()
            .map_err(|error| format!("Cannot lock subagent inbox: {error}"))?;
        let write_result = file
            .write_all(line.as_bytes())
            .and_then(|_| file.sync_all());
        let _ = file.unlock();
        write_result.map_err(|error| format!("Cannot append subagent inbox event: {error}"))?;
        if !existed {
            #[cfg(unix)]
            if let Ok(dir) = File::open(&self.inbox_directory) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }
}

pub fn legacy_agent_handle(profile_id: &str, run_id: &str) -> String {
    let stripped = run_id
        .strip_prefix("agent_")
        .or_else(|| run_id.strip_prefix("run_"))
        .unwrap_or(run_id);
    let compact: String = stripped.chars().filter(|ch| *ch != '-').take(8).collect();
    let suffix = if compact.is_empty() {
        "legacy".to_owned()
    } else {
        compact
    };
    format!("{profile_id}-{suffix}")
}

pub fn terminal_result_from_metadata(agent: &AgentMetadata) -> Result<AgentTerminalResult, String> {
    let Some(status) = agent.status.as_terminal() else {
        return Err(format!("SubAgent is not terminal: {}.", agent.handle));
    };
    Ok(AgentTerminalResult {
        run_id: agent.run_id.clone(),
        handle: agent.handle.clone(),
        parent_session_id: agent.spec.parent_session_id.clone(),
        profile_id: agent.spec.profile_id.clone(),
        description: agent.spec.description.clone(),
        mode: agent.spec.mode,
        status,
        content: agent
            .result
            .clone()
            .or_else(|| agent.error.clone())
            .unwrap_or_default(),
        child_session_id: agent.child_session_id.clone(),
        usage: agent.usage.clone(),
        tool_uses: agent.tool_uses,
        delegation: agent.spec.delegation.clone(),
        attempts: agent.attempts.clone(),
        error_category: agent.error_category,
    })
}

fn recovered_delegation_decision(
    agent: &AgentMetadata,
    result: &AgentTerminalResult,
) -> Option<HarnessDelegationDecision> {
    if result.status != AgentTerminalStatus::Failed {
        return None;
    }
    let delegation = result.delegation.clone()?;
    let failure = agent.spec.delegation_failure.clone()?;
    Some(HarnessDelegationDecision {
        interaction_id: failure.interaction_id,
        question: failure.question,
        failed: HarnessDelegationFailedRun {
            run_id: result.run_id.clone(),
            handle: result.handle.clone(),
            delegation,
            error_category: result
                .error_category
                .unwrap_or(HarnessAdapterErrorCategory::Failed),
        },
    })
}

fn parse_metadata(source: &str, expected_run_id: &str) -> Result<AgentMetadata, String> {
    let mut value: Value = serde_json::from_str(source)
        .map_err(|error| format!("Invalid SubAgent metadata for {expected_run_id}: {error}"))?;
    let Some(obj) = value.as_object_mut() else {
        return Err(format!("Invalid SubAgent metadata for {expected_run_id}."));
    };
    let legacy_agent_id = obj.remove("agentId");
    let run_id = obj
        .get("runId")
        .and_then(Value::as_str)
        .or_else(|| legacy_agent_id.as_ref().and_then(Value::as_str))
        .map(str::to_owned);
    if run_id.as_deref() != Some(expected_run_id)
        || obj.get("parentSessionId").and_then(Value::as_str).is_none()
        || obj.get("profileId").and_then(Value::as_str).is_none()
    {
        return Err(format!("Invalid SubAgent metadata for {expected_run_id}."));
    }
    let run_id = run_id.expect("verified runId");
    let profile_id = obj["profileId"]
        .as_str()
        .expect("verified profileId")
        .to_owned();
    obj.insert("runId".into(), json!(run_id));
    let valid_handle = obj
        .get("handle")
        .and_then(Value::as_str)
        .is_some_and(valid_agent_handle);
    if !valid_handle {
        obj.insert(
            "handle".into(),
            json!(legacy_agent_handle(&profile_id, &run_id)),
        );
    }
    serde_json::from_value(value)
        .map_err(|error| format!("Invalid SubAgent metadata for {expected_run_id}: {error}"))
}

fn normalize_inbox_entry(mut value: Value) -> Result<AgentInboxEntry, String> {
    let Some(obj) = value.as_object_mut() else {
        return Err("Invalid SubAgent inbox entry.".into());
    };
    let inbox_id = obj
        .get("inboxId")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let legacy_agent_id = obj.remove("agentId");
    let Some(run_id) = obj
        .get("runId")
        .and_then(Value::as_str)
        .or_else(|| legacy_agent_id.as_ref().and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return Err(format!("Invalid SubAgent inbox entry: {inbox_id}."));
    };
    let Some(profile_id) = obj
        .get("profileId")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Err(format!("Invalid SubAgent inbox entry: {inbox_id}."));
    };
    obj.insert("runId".into(), json!(run_id));
    let valid_handle = obj
        .get("handle")
        .and_then(Value::as_str)
        .is_some_and(valid_agent_handle);
    if !valid_handle {
        obj.insert(
            "handle".into(),
            json!(legacy_agent_handle(&profile_id, &run_id)),
        );
    }
    serde_json::from_value(value)
        .map_err(|error| format!("Invalid SubAgent inbox entry {inbox_id}: {error}"))
}

fn safe_id<'a>(value: &'a str, label: &str) -> Result<&'a str, String> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(format!("Invalid {label}: {value}."));
    }
    Ok(value)
}

fn valid_agent_handle(value: &str) -> bool {
    let Some((prefix, suffix)) = value.rsplit_once('-') else {
        return false;
    };
    let mut prefix_chars = prefix.chars();
    let prefix_ok = !prefix.is_empty()
        && prefix.len() <= 64
        && prefix_chars
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase())
        && prefix_chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    let suffix_ok = !suffix.is_empty()
        && suffix.len() <= 16
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric());
    prefix_ok && suffix_ok
}

fn is_positive_ordinal(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|b| (b'1'..=b'9').contains(&b)) && bytes.all(|b| b.is_ascii_digit())
}
