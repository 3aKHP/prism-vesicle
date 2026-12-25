use std::{collections::HashSet, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vesicle_session::{
    COMPACT_CHECKPOINT_KIND, PROVIDER_NATIVE_CHECKPOINT_KIND, SessionError, SessionStore,
    SnapshotHead, SnapshotOptions, is_authored_prompt, is_checkpoint_hash, load_session_snapshot,
    project_session_history, repair_compact_replacement, validate_provider_state,
};

use crate::{
    Cancellation, CheckpointAccounting, CheckpointInstall, CompactPhase, CompactReason,
    CompactTrigger, CompactionSummarizer, GenerationDefaults, ModelRef, NativeCompactionHook,
    SummaryError, TriggerBudget, UsageSource, VesicleMessage, VesicleRequest,
    build_compact_replacement_messages, build_partial_compact_prompt,
    build_portable_summary_prompt, format_compact_summary, install_compact_checkpoint,
    select_replacement,
};

pub const ERROR_NOTHING_TO_COMPACT: &str =
    "Nothing left to compact; the newest complete turn is already the retained tail.";
pub const ERROR_PENDING_INTERACTION: &str = "Resolve the pending interaction before compacting.";
const ACTIVE_SKILLS_REQUIRE_REATTACH: &str =
    "Active Skills require reattachment before compaction.";

pub struct CompactSession<'a> {
    pub root: &'a Path,
    pub session_id: &'a str,
    pub engine: &'a str,
    pub model: &'a ModelRef,
    pub system: &'a [String],
    pub generation: Option<GenerationDefaults>,
    pub instructions: Option<&'a str>,
    pub context_window: Option<f64>,
    pub cancellation: Cancellation<'a>,
}

pub struct CompactionBackend<'a> {
    pub summarizer: &'a mut dyn CompactionSummarizer,
    pub native_hook: Option<&'a mut dyn NativeCompactionHook>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillContextLoss {
    pub name: String,
    pub content_hash: String,
}

pub struct PortableCompactionOptions<'a> {
    pub expected_head: Option<&'a str>,
    pub trigger: CompactTrigger,
    pub phase: CompactPhase,
    pub reason: CompactReason,
    pub reattach: &'a [Value],
    pub lost_skills: &'a [SkillContextLoss],
    pub automatic_budget: Option<AutomaticBudget<'a>>,
}

pub struct AutomaticBudget<'a> {
    pub check: TriggerBudget,
    pub before_estimate_tokens: Option<f64>,
    pub estimate_replacement_tokens: &'a dyn Fn(&[Value]) -> f64,
    pub project_replacement_tokens: &'a dyn Fn(f64) -> f64,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PortableCompactionOutcome {
    Completed(Box<CompletedCompaction>),
    NothingToCompact,
    Cancelled { error: String },
    Failed { error: String },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletedCompaction {
    pub snapshot: Value,
    pub summary: String,
    pub checkpoint_uuid: String,
    pub messages_summarized: usize,
    pub retained_units: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_after_tokens: Option<f64>,
    pub native_projection_installed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skill_context_loss: Vec<SkillContextLoss>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationCompact {
    pub snapshot: Value,
    pub summary: String,
    pub parent_uuid: String,
    pub messages_summarized: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skill_context_loss: Vec<SkillContextLoss>,
}

pub fn has_pending_interaction(snapshot: &Value) -> bool {
    [
        "pendingGate",
        "pendingEngineSwitch",
        "pendingUserQuestion",
        "pendingPermission",
        "pendingDelegationRetry",
        "pendingDelegationDecisionRecovery",
        "pendingQualityRewrite",
        "pendingQualityDecision",
    ]
    .iter()
    .any(|key| snapshot.get(*key).is_some_and(|value| !value.is_null()))
}

pub fn run_portable_compaction(
    session: &CompactSession<'_>,
    options: PortableCompactionOptions<'_>,
    backend: &mut CompactionBackend<'_>,
) -> Result<PortableCompactionOutcome, SessionError> {
    let installed = match prepare_and_install(session, options, backend) {
        Ok(Some(installed)) => installed,
        Ok(None) => return Ok(PortableCompactionOutcome::NothingToCompact),
        Err(SummaryError::Cancelled(error)) => {
            return Ok(PortableCompactionOutcome::Cancelled { error });
        }
        Err(SummaryError::Failed(error)) => return Ok(PortableCompactionOutcome::Failed { error }),
    };

    // After publication an error reloading the snapshot is distinct from a failed attempt.
    let checkpoint_uuid = installed.record["uuid"]
        .as_str()
        .expect("appended checkpoint UUID");
    let snapshot = load_at(session, SnapshotHead::At(checkpoint_uuid))?;
    Ok(PortableCompactionOutcome::Completed(Box::new(
        CompletedCompaction {
            snapshot,
            summary: installed.summary,
            checkpoint_uuid: checkpoint_uuid.into(),
            messages_summarized: installed.evicted,
            retained_units: installed.retained,
            context_window: session.context_window,
            projected_after_tokens: installed.projected_after_tokens,
            native_projection_installed: installed.record["metadata"]["checkpoint"]
                .get("nativeProjection")
                .is_some(),
            skill_context_loss: installed.skill_context_loss,
        },
    )))
}

struct Installation {
    record: Value,
    summary: String,
    evicted: usize,
    retained: usize,
    projected_after_tokens: Option<f64>,
    skill_context_loss: Vec<SkillContextLoss>,
}

fn prepare_and_install(
    session: &CompactSession<'_>,
    options: PortableCompactionOptions<'_>,
    backend: &mut CompactionBackend<'_>,
) -> Result<Option<Installation>, SummaryError> {
    session.cancellation.check()?;
    let full = load_at(session, SnapshotHead::Latest)?;
    if options
        .expected_head
        .is_some_and(|head| full["headUuid"] != head)
    {
        return Err(SummaryError::Failed(
            "Session head changed before compaction.".into(),
        ));
    }
    require_no_pending(&full)?;
    let records = snapshot_array(&full, "records");
    if options.reattach.is_empty() && options.lost_skills.is_empty() && has_active_skills(records) {
        return Err(SummaryError::Failed(ACTIVE_SKILLS_REQUIRE_REATTACH.into()));
    }
    let Some(selection) = select_replacement(records)? else {
        return Ok(None);
    };
    let prompt =
        build_portable_summary_prompt(session.instructions, selection.previous_summary.as_deref());
    let messages = project_session_history(&selection.evicted_records)?;
    let summary = generate_summary(session, backend.summarizer, &messages, prompt)?;
    let replacement = build_compact_replacement_messages(&selection, &summary, options.reattach)?;
    let native_projection = if let Some(hook) = backend.native_hook.as_deref_mut() {
        let native = (|| {
            let messages = provider_messages(snapshot_array(&full, "messages"))?;
            let request_id = format!(
                "{}:compact:{}",
                session.session_id, selection.source_head_uuid
            );
            hook.compact(
                &VesicleRequest {
                    id: &request_id,
                    generation: None,
                    ..session.request(&messages)
                },
                session.cancellation,
            )
        })();
        session.cancellation.check()?;
        match native {
            Ok(state) => state.filter(|state| validate_provider_state(state).is_ok()),
            Err(SummaryError::Cancelled(message)) => return Err(SummaryError::Cancelled(message)),
            Err(SummaryError::Failed(_)) => None,
        }
    } else {
        None
    };
    let mut estimated_history = Vec::new();
    if options.automatic_budget.is_some() {
        estimated_history.clone_from(&replacement);
        if let Some(state) = &native_projection {
            estimated_history.push(json!({"role": "user", "content": "", "kind": PROVIDER_NATIVE_CHECKPOINT_KIND, "providerState": state}));
        }
        repair_compact_replacement(&mut estimated_history, snapshot_array(&full, "records"));
    }
    let accounting = validate_replacement(
        session.context_window,
        options.automatic_budget,
        &estimated_history,
    )?;
    let projected_after_tokens = accounting.projected_after_tokens;
    let store = SessionStore::open(session.root, session.session_id)?;
    session.cancellation.check()?;
    let record = install_compact_checkpoint(
        &store,
        CheckpointInstall {
            selection: &selection,
            summary: &summary,
            replacement_messages: replacement,
            native_projection,
            model: session.model,
            engine: session.engine,
            trigger: options.trigger,
            phase: options.phase,
            reason: options.reason,
            accounting,
            cancellation: session.cancellation,
        },
    )?;
    if record["metadata"]["checkpoint"]
        .get("nativeProjection")
        .is_some()
        && let Some(hook) = backend.native_hook.as_deref_mut()
    {
        let _ = hook.commit_compact();
    }
    if !options.lost_skills.is_empty() {
        let names = options
            .lost_skills
            .iter()
            .map(|lost| lost.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        store.append(json!({
            "role": "system",
            "content": format!(
                "Compaction could not retain the active context of {} Skill(s): {names}. Reactivate with activate_skill if the procedure is still needed.",
                options.lost_skills.len()
            ),
            "metadata": {
                "kind": "skill-context-lost",
                "skills": options.lost_skills,
            },
        }))?;
    }
    Ok(Some(Installation {
        record,
        summary,
        evicted: selection
            .evicted_records
            .iter()
            .filter(|record| record["role"] != "system")
            .count(),
        retained: selection
            .retained_records
            .iter()
            .filter(|record| record["role"] != "system")
            .count(),
        projected_after_tokens,
        skill_context_loss: options.lost_skills.to_vec(),
    }))
}

fn validate_replacement(
    window: Option<f64>,
    automatic: Option<AutomaticBudget<'_>>,
    messages: &[Value],
) -> Result<CheckpointAccounting, SummaryError> {
    let mut accounting = CheckpointAccounting {
        context_window: window,
        soft_trigger_tokens: None,
        hard_input_ceiling_tokens: None,
        before_tokens: None,
        before_source: UsageSource::Unknown,
        projected_after_tokens: None,
    };
    if let Some(automatic) = automatic {
        let estimate = (automatic.estimate_replacement_tokens)(messages);
        if let Some(before) = automatic
            .before_estimate_tokens
            .filter(|before| estimate >= *before)
        {
            return Err(SummaryError::Failed(format!(
                "Automatic compaction did not reduce the estimated next request ({estimate} replacement tokens >= {before} before compaction)."
            )));
        }
        let projected = (automatic.project_replacement_tokens)(estimate);
        let check = automatic.check;
        if projected > check.hard_input_ceiling_tokens {
            return Err(SummaryError::Failed(format!(
                "Automatic compaction could not reduce the next request below the hard ceiling ({projected} projected tokens > {}).",
                check.hard_input_ceiling_tokens
            )));
        }
        accounting.soft_trigger_tokens = Some(check.soft_trigger_tokens);
        accounting.hard_input_ceiling_tokens = Some(check.hard_input_ceiling_tokens);
        accounting.before_tokens = Some(check.projected_tokens);
        accounting.before_source = check.usage_source;
        accounting.projected_after_tokens = Some(projected);
    }
    Ok(accounting)
}

pub fn compact_conversation(
    session: &CompactSession<'_>,
    backend: &mut CompactionBackend<'_>,
) -> Result<ConversationCompact, SessionError> {
    compact_conversation_with_skills(session, &[], &[], backend)
}

pub fn compact_conversation_with_skills(
    session: &CompactSession<'_>,
    reattach: &[Value],
    lost_skills: &[SkillContextLoss],
    backend: &mut CompactionBackend<'_>,
) -> Result<ConversationCompact, SessionError> {
    match run_portable_compaction(
        session,
        PortableCompactionOptions {
            expected_head: None,
            trigger: CompactTrigger::Manual,
            phase: CompactPhase::Manual,
            reason: CompactReason::Requested,
            reattach,
            lost_skills,
            automatic_budget: None,
        },
        backend,
    )? {
        PortableCompactionOutcome::Completed(done) => Ok(ConversationCompact {
            snapshot: done.snapshot,
            summary: done.summary,
            parent_uuid: done.checkpoint_uuid,
            messages_summarized: done.messages_summarized,
            prompt: None,
            skill_context_loss: done.skill_context_loss,
        }),
        PortableCompactionOutcome::NothingToCompact => Err(SessionError::new(
            "compact.nothing_to_compact",
            ERROR_NOTHING_TO_COMPACT,
        )),
        PortableCompactionOutcome::Cancelled { error } => {
            Err(SessionError::new("compact.cancelled", error))
        }
        PortableCompactionOutcome::Failed { error } => {
            Err(SessionError::new("compact.failed", error))
        }
    }
}

pub fn compact_conversation_from_point(
    session: &CompactSession<'_>,
    pivot: &str,
    summarizer: &mut dyn CompactionSummarizer,
) -> Result<ConversationCompact, SessionError> {
    let full = load_at(session, SnapshotHead::Latest)?;
    require_no_pending(&full)?;
    let records = snapshot_array(&full, "records");
    if has_active_skills(records) {
        return Err(SummaryError::Failed(ACTIVE_SKILLS_REQUIRE_REATTACH.into()).into());
    }
    let point = records
        .iter()
        .find(|record| record["uuid"] == pivot && is_authored_prompt(record))
        .ok_or_else(|| {
            SessionError::new(
                "compact.invalid_pivot",
                "Select an authored user message on the active branch.",
            )
        })?;
    let content = point["content"].as_str().expect("authored prompt content");
    let parent = point["parentUuid"].as_str();
    let kept = load_at(
        session,
        parent.map_or(SnapshotHead::Empty, SnapshotHead::At),
    )?;
    let messages = snapshot_array(&full, "messages");
    let messages_summarized = messages
        .len()
        .saturating_sub(snapshot_array(&kept, "messages").len())
        .max(1);
    let summary = generate_summary(
        session,
        summarizer,
        messages,
        build_partial_compact_prompt(content, session.instructions),
    )?;
    let record = |role, content: &str, kind| {
        json!({
            "role": role, "content": content,
            "metadata": {"kind": kind, "engine": session.engine, "messagesSummarized": messages_summarized, "pivotMessageId": pivot}
        })
    };
    let store = SessionStore::open(session.root, session.session_id)?;
    session.cancellation.check()?;
    let appended = store.append_branch_if_head(
        full["headUuid"].as_str().expect("pivot has a head"),
        parent,
        vec![
            record(
                "system",
                "Conversation compacted from selected message.",
                "compact-boundary",
            ),
            record(
                "user",
                &format!("[conversation summary]\n{summary}"),
                "compact-summary",
            ),
        ],
    )?;
    let parent_uuid = appended[1]["uuid"].as_str().expect("appended summary UUID");
    Ok(ConversationCompact {
        snapshot: load_at(session, SnapshotHead::At(parent_uuid))?,
        summary,
        parent_uuid: parent_uuid.into(),
        messages_summarized,
        prompt: Some(content.into()),
        skill_context_loss: Vec::new(),
    })
}

fn generate_summary(
    session: &CompactSession<'_>,
    summarizer: &mut dyn CompactionSummarizer,
    history: &[Value],
    prompt: String,
) -> Result<String, SummaryError> {
    session.cancellation.check()?;
    let mut messages = provider_messages(history)?;
    messages.push(
        serde_json::from_value(json!({"role": "user", "content": prompt}))
            .expect("summary prompt message"),
    );
    let response = summarizer.summarize(&session.request(&messages), session.cancellation);
    session.cancellation.check()?;
    let summary = format_compact_summary(&response?);
    if summary.is_empty() {
        return Err(SummaryError::Failed(
            "Failed to generate conversation summary.".into(),
        ));
    }
    Ok(summary)
}

fn provider_messages(messages: &[Value]) -> Result<Vec<VesicleMessage>, SummaryError> {
    messages
        .iter()
        .map(|message| {
            VesicleMessage::deserialize(message)
                .map_err(|error| SummaryError::Failed(error.to_string()))
        })
        .collect()
}

impl CompactSession<'_> {
    fn request<'a>(&'a self, messages: &'a [VesicleMessage]) -> VesicleRequest<'a> {
        VesicleRequest {
            id: self.session_id,
            model: self.model,
            system: self.system,
            messages,
            tools: &[],
            generation: self.generation,
        }
    }
}

// Keep the durable derivation aligned with core/skills/activation-derivation.ts.
fn has_active_skills(records: &[Value]) -> bool {
    let mut lost = HashSet::new();
    for record in records.iter().rev() {
        let metadata = &record["metadata"];
        let activation = match (record["role"].as_str(), metadata["kind"].as_str()) {
            (Some("system"), Some(COMPACT_CHECKPOINT_KIND)) => {
                return snapshot_array(&metadata["checkpoint"], "replacementMessages")
                    .iter()
                    .filter(|message| message["kind"] == "skill-activation-reattach")
                    .filter_map(|message| reattached_skill_name(message["content"].as_str()?))
                    .any(|name| !lost.contains(name));
            }
            (Some("system"), Some("skill-context-lost")) => {
                lost.extend(
                    snapshot_array(metadata, "skills")
                        .iter()
                        .filter_map(|skill| skill["name"].as_str()),
                );
                continue;
            }
            (Some("tool"), _) if metadata["skillEvent"]["kind"] == "skill_activation" => {
                &metadata["skillEvent"]
            }
            (Some("user"), Some("skill-activation")) => metadata,
            _ => continue,
        };
        if activation["contentHash"].is_string()
            && activation["name"]
                .as_str()
                .is_some_and(|name| !lost.contains(name))
        {
            return true;
        }
    }
    false
}

fn reattached_skill_name(content: &str) -> Option<&str> {
    content
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .find_map(|line| {
            let marker = line
                .strip_prefix("[skill_activation name=\"")?
                .strip_suffix("\" status=\"reattached\"]")?;
            let (name, rest) = marker.split_once("\" scope=\"")?;
            let (scope, hash) = rest.split_once("\" hash=\"")?;
            (!name.is_empty()
                && !name.contains('"')
                && !scope.contains('"')
                && is_checkpoint_hash(hash))
            .then_some(name)
        })
}

fn require_no_pending(snapshot: &Value) -> Result<(), SessionError> {
    if has_pending_interaction(snapshot) {
        return Err(SessionError::new(
            "compact.pending_interaction",
            ERROR_PENDING_INTERACTION,
        ));
    }
    Ok(())
}

fn load_at(session: &CompactSession<'_>, head: SnapshotHead<'_>) -> Result<Value, SessionError> {
    load_session_snapshot(
        session.root,
        session.session_id,
        SnapshotOptions {
            head,
            ..SnapshotOptions::default()
        },
    )
}

pub(crate) fn snapshot_array<'a>(snapshot: &'a Value, key: &str) -> &'a [Value] {
    snapshot[key].as_array().map_or(&[], Vec::as_slice)
}
