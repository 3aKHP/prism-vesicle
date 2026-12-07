use serde::Serialize;
use serde_json::{Value, json};
use vesicle_session::{
    COMPACT_CHECKPOINT_KIND, SessionError, SessionStore, parse_compact_checkpoint,
    project_session_history,
};

use crate::{Cancellation, ModelRef, ProviderStateEnvelope, ReplacementSelection, UsageSource};

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompactPhase {
    PreTurn,
    MidTurn,
    Manual,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompactReason {
    Requested,
    SoftThreshold,
    HardCeiling,
    ModelSwitch,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactTrigger {
    Manual,
    Auto,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointAccounting {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub soft_trigger_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hard_input_ceiling_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_tokens: Option<f64>,
    pub before_source: UsageSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_after_tokens: Option<f64>,
}

pub struct CheckpointInstall<'a> {
    pub selection: &'a ReplacementSelection,
    pub summary: &'a str,
    pub replacement_messages: Vec<Value>,
    pub native_projection: Option<ProviderStateEnvelope>,
    pub model: &'a ModelRef,
    pub engine: &'a str,
    pub trigger: CompactTrigger,
    pub phase: CompactPhase,
    pub reason: CompactReason,
    pub accounting: CheckpointAccounting,
    pub cancellation: Cancellation<'a>,
}

pub fn build_compact_replacement_messages(
    selection: &ReplacementSelection,
    summary: &str,
    reattach: &[Value],
) -> Result<Vec<Value>, SessionError> {
    let mut messages = vec![json!({
        "role": "user", "content": format!("[conversation summary]\n{summary}"), "kind": "compact-summary"
    })];
    messages.extend_from_slice(reattach);
    messages.extend(project_session_history(&selection.retained_records)?);
    Ok(messages)
}

pub fn install_compact_checkpoint(
    store: &SessionStore,
    request: CheckpointInstall<'_>,
) -> Result<Value, SessionError> {
    let selection = request.selection;
    let head = &selection.source_head_uuid;
    let mut checkpoint = json!({
        "version": 1, "strategy": "portable-summary", "sourceHeadUuid": head,
        "trigger": request.trigger, "phase": request.phase, "reason": request.reason,
        "createdWith": {"providerId": request.model.provider, "model": request.model.model, "engine": request.engine},
        "replacementMessages": request.replacement_messages,
        "summary": {"text": request.summary, "evictedLogicalTurnIds": selection.evicted_logical_turn_ids, "evictedProviderRoundIds": selection.evicted_provider_round_ids},
        "retained": {"logicalTurnIds": selection.retained_logical_turn_ids, "providerRoundIds": selection.retained_provider_round_ids},
        "accounting": request.accounting,
    });
    if let Some(state) = request.native_projection {
        checkpoint["nativeProjection"] = json!({"sourceHeadUuid": head, "state": state});
    }
    let checkpoint = parse_compact_checkpoint(&checkpoint)?;
    store.append_if_head_guarded(
        head,
        json!({
            "role": "system", "content": "Conversation compacted into a portable checkpoint.",
            "metadata": {"kind": COMPACT_CHECKPOINT_KIND, "checkpoint": checkpoint}
        }),
        || {
            request
                .cancellation
                .check_before_publication()
                .map_err(SessionError::from)
        },
    )
}
