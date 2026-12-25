use std::{collections::BTreeSet, path::Path, sync::OnceLock};

use regress::{Flags, Regex};
use serde_json::{Value, json};
use vesicle_agent_loop::provider::{ResponseUsage, ToolCall, VesicleResponse};
use vesicle_harness::QualityMode;
use vesicle_session::{SessionStore, SnapshotOptions, load_session_snapshot};

use crate::{
    detector::evaluate_quality_candidate,
    targets::{durable_quality_targets, is_scene_file_path, quality_candidate_type_for_producer},
    types::{
        DetectorStatus, DurableQualityState, ExperimentalQualityProfileSnapshot, QualityAction,
        QualityArtifactReadResult, QualityArtifactTarget, QualityAssessment, QualityCandidate,
        QualityCandidateType, QualityDecision, QualityDecisionAction, QualityDecisionCandidate,
        QualityDecisionPhase, QualityDecisionPoint, QualityDecisionReason, QualityDecisionRequest,
        QualityDecisionTargetRef, QualityError, QualityEvaluation, QualityEvent,
        QualityEventTarget, QualityFinding, QualityFindingSource, QualityFindingSummary,
        QualityJudgeStatus, QualityOutcome, QualityResolution, QualityResolutionKind,
        QualityRewriteState, QualityRuntimeContext, QualityTargetKind, QualityTargetStatus,
        QualityTargetWarningReason, QualityWarning, QualityWarningReason, bounded_usage,
        quality_mode_str, sha256_hex,
    },
};

pub const MAX_QUALITY_REWRITE_ATTEMPTS: usize = 2;

#[derive(Clone, Debug)]
pub struct TargetEvaluation {
    pub target: QualityArtifactTarget,
    pub candidate: QualityCandidate,
    pub evaluation: QualityEvaluation,
    pub warning_reason: Option<QualityTargetWarningReason>,
}

#[derive(Clone, Debug)]
pub struct BoundQualityEvaluation {
    pub mode: QualityMode,
    pub candidate: QualityCandidate,
    pub evaluation: QualityEvaluation,
    pub assessments: Vec<QualityAssessment>,
    pub outcome: QualityOutcome,
    pub action: QualityAction,
    pub decision: QualityDecision,
    pub event: QualityEvent,
    pub target_evaluations: Option<Vec<TargetEvaluation>>,
}

#[derive(Clone, Debug)]
pub enum QualityDecisionSettlement {
    Accepted {
        warning_id: String,
    },
    Stopped {
        warning_id: String,
    },
    RetryAuthorized {
        warning_id: String,
        feedback: String,
        next_state: Box<QualityRewriteState>,
    },
}

pub fn quality_mode_for_engine(
    runtime: Option<&QualityRuntimeContext>,
    engine: &str,
) -> QualityMode {
    runtime
        .and_then(|rt| rt.engine_modes.get(engine).copied())
        .unwrap_or(QualityMode::Off)
}

pub fn quality_mode_for_agent(runtime: Option<&QualityRuntimeContext>, agent: &str) -> QualityMode {
    runtime
        .and_then(|rt| rt.agent_modes.get(agent).copied())
        .unwrap_or(QualityMode::Off)
}

pub fn should_buffer_quality_output(mode: QualityMode) -> bool {
    matches!(mode, QualityMode::Rewrite | QualityMode::Strict)
}

pub fn quality_candidate_parts(response: &VesicleResponse) -> Vec<String> {
    let mut parts = Vec::new();
    if !response.content.trim().is_empty() {
        parts.push(response.content.clone());
    }
    parts.extend(quality_mutation_parts(response));
    parts
}

pub fn quality_mutation_parts(response: &VesicleResponse) -> Vec<String> {
    response
        .tool_calls
        .iter()
        .filter_map(mutation_content)
        .collect()
}

pub fn quality_mutation_parts_for_producer(
    response: &VesicleResponse,
    producer: &str,
) -> Vec<String> {
    if producer == "weaver-orch" {
        return Vec::new();
    }
    response
        .tool_calls
        .iter()
        .filter(|call| {
            !((producer == "weaver" || producer == "scene-writer") && !is_scene_mutation(call))
        })
        .filter_map(mutation_content)
        .collect()
}

pub fn is_quality_boundary(response: &VesicleResponse) -> bool {
    response.tool_calls.is_empty()
        || response
            .tool_calls
            .iter()
            .any(|call| call.name == "request_confirmation" || call.name == "ask_user_question")
}

pub fn evaluate_bound_quality(
    runtime: &QualityRuntimeContext,
    producer: &str,
    mode: QualityMode,
    content: &str,
    attempt: usize,
    state: &mut QualityRewriteState,
    usage: Option<&ResponseUsage>,
) -> Result<Option<BoundQualityEvaluation>, QualityError> {
    let Some(candidate_type) = quality_candidate_type_for_producer(producer) else {
        return Ok(None);
    };
    if matches!(mode, QualityMode::Off | QualityMode::Analyze) {
        return Ok(None);
    }
    let candidate = QualityCandidate {
        producer: producer.to_owned(),
        candidate_type,
        content: extract_prose_candidate(candidate_type, content),
        protected_ranges: Vec::new(),
    };
    let evaluation = evaluate_quality_candidate(&candidate, &runtime.rules)?;
    let decision = decide_prose(mode, &evaluation, state);
    let inconclusive = evaluation.detector_status == DetectorStatus::BudgetExhausted;
    let (outcome, action) = quality_policy(mode, &evaluation, decision, inconclusive);
    let assessment = QualityAssessment {
        target_id: format!("assistant:{}", evaluation.candidate_hash),
        candidate_hash: evaluation.candidate_hash.clone(),
        detector_findings: evaluation.findings.clone(),
        judge_findings: Vec::new(),
        judge_status: QualityJudgeStatus::NotRun,
    };
    let event = build_quality_event(
        runtime,
        producer,
        mode,
        attempt,
        candidate_type,
        &evaluation,
        decision,
        outcome,
        action,
        usage,
        None,
    );
    Ok(Some(BoundQualityEvaluation {
        mode,
        candidate,
        evaluation,
        assessments: vec![assessment],
        outcome,
        action,
        decision,
        event,
        target_evaluations: None,
    }))
}

pub fn evaluate_bound_quality_targets(
    runtime: &QualityRuntimeContext,
    producer: &str,
    mode: QualityMode,
    targets: &[QualityArtifactReadResult],
    attempt: usize,
    state: &mut QualityRewriteState,
    usage: Option<&ResponseUsage>,
) -> Result<Option<BoundQualityEvaluation>, QualityError> {
    let Some(candidate_type) = quality_candidate_type_for_producer(producer) else {
        return Ok(None);
    };
    if matches!(mode, QualityMode::Off | QualityMode::Analyze) || targets.is_empty() {
        return Ok(None);
    }

    let mut target_evaluations = Vec::with_capacity(targets.len());
    for item in targets {
        let candidate = QualityCandidate {
            producer: producer.to_owned(),
            candidate_type,
            content: extract_prose_candidate(candidate_type, item.content.as_deref().unwrap_or("")),
            protected_ranges: Vec::new(),
        };
        let evaluation = evaluate_quality_candidate(&candidate, &runtime.rules)?;
        let warning_reason = item.warning_reason.or_else(|| {
            (evaluation.detector_status == DetectorStatus::BudgetExhausted)
                .then_some(QualityTargetWarningReason::DetectorBudgetExhausted)
        });
        target_evaluations.push(TargetEvaluation {
            target: item.target.clone(),
            candidate,
            evaluation,
            warning_reason,
        });
    }

    let evaluation = aggregate_target_evaluations(&target_evaluations);
    let decision = decide_targets(mode, &mut target_evaluations, state);
    // Sync rejected_hashes back into state.targets so future rounds remember them.
    for te in &target_evaluations {
        if let Some(st) = state.targets.iter_mut().find(|t| t.id == te.target.id) {
            st.rejected_hashes = te.target.rejected_hashes.clone();
            st.post_image_hash = te.target.post_image_hash.clone();
            st.bytes = te.target.bytes;
        }
    }
    let inconclusive = target_evaluations
        .iter()
        .any(|t| t.warning_reason.is_some());
    let (outcome, action) = quality_policy(mode, &evaluation, decision, inconclusive);
    let candidate = QualityCandidate {
        producer: producer.to_owned(),
        candidate_type,
        content: target_evaluations
            .iter()
            .map(|t| t.candidate.content.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        protected_ranges: Vec::new(),
    };
    let assessments = target_evaluations
        .iter()
        .map(|te| QualityAssessment {
            target_id: te.target.id.clone(),
            candidate_hash: te.evaluation.candidate_hash.clone(),
            detector_findings: te.evaluation.findings.clone(),
            judge_findings: Vec::new(),
            judge_status: QualityJudgeStatus::NotRun,
        })
        .collect();
    let event = build_quality_event(
        runtime,
        producer,
        mode,
        attempt,
        candidate_type,
        &evaluation,
        decision,
        outcome,
        action,
        usage,
        Some(&target_evaluations),
    );
    Ok(Some(BoundQualityEvaluation {
        mode,
        candidate,
        evaluation,
        assessments,
        outcome,
        action,
        decision,
        event,
        target_evaluations: Some(target_evaluations),
    }))
}

pub fn quality_rewrite_feedback(
    result: &BoundQualityEvaluation,
    include_candidate: bool,
) -> String {
    let mut payload = json!({
        "category": "quality_rewrite_required",
        "guard": "anti-ai-flavor",
        "attempt": result.event.attempt + 1,
        "maxRewriteAttempts": MAX_QUALITY_REWRITE_ATTEMPTS,
        "candidateHash": result.evaluation.candidate_hash,
        "findings": feedback_findings(&result.evaluation.blocking_findings),
    });
    if include_candidate {
        payload["rejectedCandidate"] = json!(result.candidate.content);
    }
    if let Some(target_evals) = &result.target_evaluations {
        let targets: Vec<Value> = target_evals
            .iter()
            .filter(|t| !t.evaluation.blocking_findings.is_empty())
            .map(|t| {
                json!({
                    "targetId": t.target.id,
                    "path": t.target.path,
                    "postImageHash": t.target.post_image_hash,
                    "requirement": "Mutate this same path, then let the host recheck its complete post-image.",
                    "findings": feedback_findings(&t.evaluation.blocking_findings),
                })
            })
            .collect();
        payload["targets"] = Value::Array(targets);
    }
    payload.to_string()
}

pub fn quality_decision_candidate(response: &VesicleResponse) -> QualityDecisionCandidate {
    QualityDecisionCandidate {
        response_id: response.id.clone(),
        content: response.content.clone(),
        tool_calls: response.tool_calls.clone(),
        reasoning_content: response.reasoning_content.clone(),
        thinking_blocks: response.thinking_blocks.clone(),
        web_search: response.web_search.clone(),
        provider_state: response.provider_state.clone(),
        finish_reason: response.finish_reason.clone(),
        usage: response.usage.clone(),
    }
}

pub fn build_durable_quality_state(
    runtime: &QualityRuntimeContext,
    producer: &str,
    state: &QualityRewriteState,
) -> DurableQualityState {
    DurableQualityState {
        producer: producer.to_owned(),
        pack_id: runtime.pack_id.clone(),
        pack_version: runtime.pack_version.clone(),
        manifest_sha256: runtime.manifest_sha256.clone(),
        rule_version: runtime.rule_manifest.version.clone(),
        rule_source_hash: runtime.rule_manifest.source_hash.clone(),
        attempts: state.attempts,
        rejected_hashes: state.rejected_hashes.iter().cloned().collect(),
        candidate_parts: state.candidate_parts.clone(),
        targets: durable_quality_targets(&state.targets),
        warning_id: state.warning_id.clone(),
        warning_target_ids: state.warning_target_ids.clone(),
        candidate: state.candidate.clone(),
        experimental_judge: state.experimental_judge.clone(),
    }
}

pub fn record_quality_event(
    session: &SessionStore,
    result: &BoundQualityEvaluation,
) -> Result<Value, QualityError> {
    let event_json = serde_json::to_value(&result.event).map_err(|error| {
        QualityError::new(
            "quality.serialize_failed",
            format!("Serialize quality event: {error}"),
        )
    })?;
    Ok(session.append(json!({
        "role": "system",
        "content": "",
        "metadata": {
            "kind": "quality-event",
            "qualityEvent": event_json,
        }
    }))?)
}

pub fn record_pending_quality_check(
    session: &SessionStore,
    durable: &DurableQualityState,
) -> Result<Value, QualityError> {
    let state_json = serde_json::to_value(durable).map_err(|error| {
        QualityError::new(
            "quality.serialize_failed",
            format!("Serialize quality state: {error}"),
        )
    })?;
    Ok(session.append(json!({
        "role": "system",
        "content": "",
        "metadata": {
            "kind": "quality-check-pending",
            "qualityRewrite": state_json,
        }
    }))?)
}

pub fn record_rejected_quality_round(
    session: &SessionStore,
    runtime: &QualityRuntimeContext,
    producer: &str,
    model: &str,
    response: &VesicleResponse,
    result: &BoundQualityEvaluation,
    state: &QualityRewriteState,
) -> Result<String, QualityError> {
    let mut persisted = build_durable_quality_state(runtime, producer, state);
    persisted.candidate_parts.clear();
    persisted.candidate = Some(quality_decision_candidate(response));
    let state_json = serde_json::to_value(&persisted).map_err(|error| {
        QualityError::new(
            "quality.serialize_failed",
            format!("Serialize rewrite state: {error}"),
        )
    })?;

    if !response.tool_calls.is_empty() {
        let feedback = quality_rewrite_feedback(result, false);
        let mut records = Vec::with_capacity(response.tool_calls.len() + 1);
        let mut assistant_meta = json!({
            "kind": "quality-rejected-candidate",
            "engine": producer,
            "model": model,
            "providerResponseId": response.id,
            "candidateHash": result.evaluation.candidate_hash,
            "toolCalls": response.tool_calls,
        });
        if let Some(ws) = &response.web_search {
            assistant_meta["webSearch"] = ws.clone();
        }
        if let Some(ps) = &response.provider_state {
            assistant_meta["providerState"] = ps.clone();
        }
        records.push(json!({
            "role": "assistant",
            "content": "",
            "metadata": assistant_meta,
        }));
        let tool_content = json!({ "ok": false, "result": feedback }).to_string();
        for call in &response.tool_calls {
            records.push(json!({
                "role": "tool",
                "content": tool_content,
                "metadata": {
                    "name": call.name,
                    "ok": false,
                    "toolCallId": call.id,
                    "kind": "quality-rewrite-feedback",
                    "candidateHash": result.evaluation.candidate_hash,
                    "qualityRewrite": state_json,
                }
            }));
        }
        session.append_many(records)?;
        return Ok(feedback);
    }

    let feedback = quality_rewrite_feedback(result, true);
    session.append(json!({
        "role": "user",
        "content": feedback,
        "metadata": {
            "kind": "quality-rewrite-feedback",
            "candidateHash": result.evaluation.candidate_hash,
            "qualityRewrite": state_json,
        }
    }))?;
    Ok(feedback)
}

#[allow(clippy::too_many_arguments)]
pub fn pause_for_quality_decision(
    session: &SessionStore,
    runtime: &QualityRuntimeContext,
    producer: &str,
    response: &VesicleResponse,
    result: &BoundQualityEvaluation,
    state: &mut QualityRewriteState,
    phase: QualityDecisionPhase,
    candidate_recorded: bool,
) -> Result<QualityDecisionPoint, QualityError> {
    let warning_targets: Vec<QualityEventTarget> = result
        .event
        .targets
        .iter()
        .filter(|t| t.status == QualityTargetStatus::Warning && t.warning_reason.is_none())
        .cloned()
        .collect();
    let warning_id = match &state.warning_id {
        Some(id) => id.clone(),
        None => {
            let uuid = vesicle_permissions::new_uuid().map_err(|error| {
                QualityError::new(
                    "quality.uuid_failed",
                    format!("Generate warning id: {error}"),
                )
            })?;
            format!("quality-warning_{uuid}")
        }
    };
    state.warning_id = Some(warning_id.clone());
    state.warning_target_ids = Some(warning_targets.iter().map(|t| t.id.clone()).collect());
    let candidate = quality_decision_candidate(response);
    state.candidate = Some(candidate.clone());
    let mut durable = build_durable_quality_state(runtime, producer, state);
    durable.candidate_parts.clear();

    let warning = QualityWarning {
        id: warning_id.clone(),
        guard: "anti-ai-flavor".into(),
        reason: QualityWarningReason::Exhausted,
        producer: producer.to_owned(),
        attempt: state.attempts,
        targets: warning_targets.clone(),
    };
    let request = QualityDecisionRequest {
        id: warning_id,
        reason: QualityDecisionReason::Exhausted,
        producer: producer.to_owned(),
        finding_count: warning_targets.iter().map(|t| t.finding_ids.len()).sum(),
        targets: warning_targets
            .iter()
            .map(|t| QualityDecisionTargetRef {
                id: t.id.clone(),
                path: t.path.clone(),
                finding_ids: t.finding_ids.clone(),
            })
            .collect(),
        can_retry: true,
        blocked_reason: None,
    };
    let point = QualityDecisionPoint {
        request,
        warning: warning.clone(),
        quality_state: durable,
        candidate,
        phase,
        candidate_recorded,
    };
    let warning_json = serde_json::to_value(&warning).map_err(|error| {
        QualityError::new(
            "quality.serialize_failed",
            format!("Serialize warning: {error}"),
        )
    })?;
    let point_json = serde_json::to_value(&point).map_err(|error| {
        QualityError::new(
            "quality.serialize_failed",
            format!("Serialize decision point: {error}"),
        )
    })?;
    session.append(json!({
        "role": "system",
        "content": quality_warning_text(&warning),
        "metadata": {
            "kind": "quality-warning",
            "qualityWarning": warning_json,
            "qualityDecision": point_json,
        }
    }))?;
    Ok(point)
}

#[derive(Clone, Debug)]
pub struct PendingQualityRecovery {
    pub decision: Option<QualityDecisionPoint>,
    pub rewrite: Option<DurableQualityState>,
}

/// Recover durable pending quality state from the session snapshot after restart.
pub fn recover_pending_quality(
    root: &Path,
    session_id: &str,
) -> Result<PendingQualityRecovery, QualityError> {
    let snapshot = load_session_snapshot(root, session_id, SnapshotOptions::default())?;
    let decision = snapshot
        .get("pendingQualityDecision")
        .filter(|v| !v.is_null())
        .map(|v| {
            serde_json::from_value::<QualityDecisionPoint>(v.clone()).map_err(|error| {
                QualityError::new(
                    "quality.invalid_pending_decision",
                    format!("Malformed pending quality decision: {error}"),
                )
            })
        })
        .transpose()?;
    let rewrite = snapshot
        .get("pendingQualityRewrite")
        .filter(|v| !v.is_null())
        .map(|v| {
            serde_json::from_value::<DurableQualityState>(v.clone()).map_err(|error| {
                QualityError::new(
                    "quality.invalid_pending_rewrite",
                    format!("Malformed pending quality rewrite: {error}"),
                )
            })
        })
        .transpose()?;
    Ok(PendingQualityRecovery { decision, rewrite })
}

/// Verify that the active Harness, Rule Pack, and optional experimental judge match
/// the persisted quality state before authorizing a retry.
pub fn verify_quality_retry_identity(
    runtime: &QualityRuntimeContext,
    expected_engine: &str,
    persisted: &DurableQualityState,
    active_experimental_judge: Option<&ExperimentalQualityProfileSnapshot>,
) -> Result<(), QualityError> {
    if persisted.producer != expected_engine {
        return Err(QualityError::new(
            "quality.engine_mismatch",
            "Pending quality decision Engine does not match the requested continuation.",
        ));
    }
    if persisted.pack_id != runtime.pack_id
        || persisted.pack_version != runtime.pack_version
        || persisted.manifest_sha256 != runtime.manifest_sha256
        || persisted.rule_version != runtime.rule_manifest.version
        || persisted.rule_source_hash != runtime.rule_manifest.source_hash
    {
        return Err(QualityError::new(
            "quality.identity_mismatch",
            "Active Harness or anti-ai-flavor Rule Pack changed; retry is refused.",
        ));
    }
    if let Some(expected_judge) = &persisted.experimental_judge {
        let matches = active_experimental_judge.is_some_and(|active| {
            active.config_identity == expected_judge.config_identity
                && active.mode == expected_judge.mode
                && active.provider_id == expected_judge.provider_id
                && active.model_id == expected_judge.model_id
                && active.protocol == expected_judge.protocol
                && active.judge_timeout_ms == expected_judge.judge_timeout_ms
        });
        if !matches {
            return Err(QualityError::new(
                "quality.judge_identity_mismatch",
                "Experimental Semantic Judge configuration changed; retry is refused.",
            ));
        }
    }
    Ok(())
}

/// Settle a pending `QualityDecisionPoint` or interrupted `pendingQualityRewrite`
/// (`accept`, `stop`, or `retry`) durably in the session.
pub fn settle_quality_decision(
    root: &Path,
    session_id: &str,
    runtime: &QualityRuntimeContext,
    expected_engine: &str,
    action: QualityDecisionAction,
    active_experimental_judge: Option<&ExperimentalQualityProfileSnapshot>,
) -> Result<QualityDecisionSettlement, QualityError> {
    let snapshot = load_session_snapshot(root, session_id, SnapshotOptions::default())?;
    let point: Option<QualityDecisionPoint> = snapshot
        .get("pendingQualityDecision")
        .filter(|v| !v.is_null())
        .map(|v| {
            serde_json::from_value(v.clone()).map_err(|error| {
                QualityError::new(
                    "quality.invalid_pending_decision",
                    format!("Malformed pending quality decision: {error}"),
                )
            })
        })
        .transpose()?;
    let pending_rewrite: Option<DurableQualityState> = snapshot
        .get("pendingQualityRewrite")
        .filter(|v| !v.is_null())
        .map(|v| {
            serde_json::from_value(v.clone()).map_err(|error| {
                QualityError::new(
                    "quality.invalid_pending_rewrite",
                    format!("Malformed pending quality rewrite: {error}"),
                )
            })
        })
        .transpose()?;

    if let Some(point) = point {
        return settle_decision_point(
            root,
            session_id,
            &snapshot,
            point,
            runtime,
            expected_engine,
            action,
            active_experimental_judge,
        );
    }
    if let Some(pending) = pending_rewrite {
        return settle_interrupted_rewrite(
            root,
            session_id,
            &snapshot,
            pending,
            runtime,
            expected_engine,
            action,
            active_experimental_judge,
        );
    }
    Err(QualityError::new(
        "quality.no_pending_decision",
        "Session does not have a pending Output Quality Guard decision.",
    ))
}

#[allow(clippy::too_many_arguments)]
fn settle_decision_point(
    root: &Path,
    session_id: &str,
    snapshot: &Value,
    point: QualityDecisionPoint,
    runtime: &QualityRuntimeContext,
    expected_engine: &str,
    action: QualityDecisionAction,
    active_experimental_judge: Option<&ExperimentalQualityProfileSnapshot>,
) -> Result<QualityDecisionSettlement, QualityError> {
    if point.request.producer != expected_engine {
        return Err(QualityError::new(
            "quality.engine_mismatch",
            "Pending quality decision Engine does not match the requested continuation.",
        ));
    }

    let session = SessionStore::open(root, session_id)?;
    let answered_ids = durable_answered_call_ids(snapshot);
    let recorded_assistant_calls = durable_assistant_call_ids(snapshot);

    match action {
        QualityDecisionAction::Retry => {
            verify_quality_retry_identity(
                runtime,
                expected_engine,
                &point.quality_state,
                active_experimental_judge,
            )?;
            let feedback = quality_decision_feedback(&point);
            let mut records = vec![json!({
                "role": "system",
                "content": "",
                "metadata": {
                    "kind": "quality-retry-intent",
                    "warningId": point.warning.id,
                    "attempt": point.quality_state.attempts + 1,
                }
            })];
            let state_json = serde_json::to_value(&point.quality_state).map_err(|error| {
                QualityError::new("quality.serialize_failed", error.to_string())
            })?;
            let unanswered: Vec<&ToolCall> = point
                .candidate
                .tool_calls
                .iter()
                .filter(|c| !answered_ids.contains(c.id.as_str()))
                .collect();
            if unanswered.is_empty() {
                records.push(json!({
                    "role": "user",
                    "content": feedback,
                    "metadata": {
                        "kind": "quality-rewrite-feedback",
                        "warningId": point.warning.id,
                        "qualityRewrite": state_json,
                    }
                }));
            } else {
                let all_calls_recorded = point
                    .candidate
                    .tool_calls
                    .iter()
                    .all(|call| recorded_assistant_calls.contains(call.id.as_str()));
                if point.phase == QualityDecisionPhase::BeforeMutations
                    && !point.candidate_recorded
                    && !all_calls_recorded
                {
                    records.push(rejected_candidate_record(&point));
                }
                let content = json!({ "ok": false, "result": feedback }).to_string();
                for call in unanswered {
                    records.push(json!({
                        "role": "tool",
                        "content": content,
                        "metadata": {
                            "kind": "quality-rewrite-feedback",
                            "name": call.name,
                            "ok": false,
                            "toolCallId": call.id,
                            "warningId": point.warning.id,
                            "qualityRewrite": state_json,
                        }
                    }));
                }
            }
            session.append_many(records)?;
            let next_state = QualityRewriteState {
                attempts: point.quality_state.attempts,
                rejected_hashes: point.quality_state.rejected_hashes.into_iter().collect(),
                candidate_parts: point.quality_state.candidate_parts,
                targets: crate::targets::hydrate_quality_targets(&point.quality_state.targets),
                warning_id: Some(point.warning.id.clone()),
                warning_target_ids: Some(
                    point.warning.targets.iter().map(|t| t.id.clone()).collect(),
                ),
                candidate: Some(point.candidate),
                experimental_judge: point.quality_state.experimental_judge,
            };
            Ok(QualityDecisionSettlement::RetryAuthorized {
                warning_id: point.warning.id,
                feedback,
                next_state: Box::new(next_state),
            })
        }
        QualityDecisionAction::Accept => {
            let mut records = Vec::new();
            if !point.candidate_recorded {
                records.push(assistant_candidate_record(&point.candidate));
            }
            if point.phase == QualityDecisionPhase::BeforeMutations {
                for call in &point.candidate.tool_calls {
                    if is_deferred_interaction_call(&call.name) {
                        continue;
                    }
                    records.push(json!({
                        "role": "tool",
                        "content": json!({
                            "ok": false,
                            "result": "Tool was not executed while a quality decision was pending. Retry it after the interaction."
                        }).to_string(),
                        "metadata": {
                            "kind": "quality-decision-deferred-tool",
                            "name": call.name,
                            "ok": false,
                            "toolCallId": call.id,
                        }
                    }));
                }
            }
            records.push(resolution_record(
                &point.warning,
                QualityResolutionKind::AcceptedByUser,
            )?);
            records.push(json!({
                "role": "system",
                "content": "",
                "metadata": {
                    "kind": "quality-check-cleared",
                    "warningId": point.warning.id,
                }
            }));
            session.append_many(records)?;
            Ok(QualityDecisionSettlement::Accepted {
                warning_id: point.warning.id,
            })
        }
        QualityDecisionAction::Stop => {
            let mut records = Vec::new();
            if point.candidate_recorded || !point.candidate.tool_calls.is_empty() {
                if !point.candidate_recorded
                    && !point
                        .candidate
                        .tool_calls
                        .iter()
                        .all(|call| recorded_assistant_calls.contains(call.id.as_str()))
                {
                    records.push(rejected_candidate_record(&point));
                }
                for call in &point.candidate.tool_calls {
                    if answered_ids.contains(call.id.as_str()) {
                        continue;
                    }
                    records.push(json!({
                        "role": "tool",
                        "content": json!({ "ok": false, "result": "Quality decision stopped by the user." }).to_string(),
                        "metadata": {
                            "kind": "quality-decision-stopped-tool",
                            "name": call.name,
                            "ok": false,
                            "toolCallId": call.id,
                        }
                    }));
                }
            }
            records.push(resolution_record(
                &point.warning,
                QualityResolutionKind::StoppedByUser,
            )?);
            records.push(json!({
                "role": "system",
                "content": "",
                "metadata": {
                    "kind": "quality-check-cleared",
                    "warningId": point.warning.id,
                }
            }));
            session.append_many(records)?;
            Ok(QualityDecisionSettlement::Stopped {
                warning_id: point.warning.id,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn settle_interrupted_rewrite(
    root: &Path,
    session_id: &str,
    snapshot: &Value,
    pending: DurableQualityState,
    runtime: &QualityRuntimeContext,
    expected_engine: &str,
    action: QualityDecisionAction,
    active_experimental_judge: Option<&ExperimentalQualityProfileSnapshot>,
) -> Result<QualityDecisionSettlement, QualityError> {
    if pending.producer != expected_engine {
        return Err(QualityError::new(
            "quality.engine_mismatch",
            "Pending quality decision Engine does not match the requested continuation.",
        ));
    }
    if action == QualityDecisionAction::Retry {
        verify_quality_retry_identity(
            runtime,
            expected_engine,
            &pending,
            active_experimental_judge,
        )?;
        let warning_id = pending.warning_id.clone().unwrap_or_default();
        let next_state = QualityRewriteState {
            attempts: pending.attempts,
            rejected_hashes: pending.rejected_hashes.into_iter().collect(),
            candidate_parts: pending.candidate_parts,
            targets: crate::targets::hydrate_quality_targets(&pending.targets),
            warning_id: pending.warning_id,
            warning_target_ids: pending.warning_target_ids,
            candidate: pending.candidate,
            experimental_judge: pending.experimental_judge,
        };
        return Ok(QualityDecisionSettlement::RetryAuthorized {
            warning_id,
            feedback: String::new(),
            next_state: Box::new(next_state),
        });
    }

    let last_event = snapshot["qualityEvents"].as_array().and_then(|events| {
        events
            .iter()
            .rev()
            .filter_map(|v| serde_json::from_value::<QualityEvent>(v.clone()).ok())
            .find(|event| event.producer == pending.producer)
    });
    let warning = interrupted_warning(&pending, last_event.as_ref())?;
    let warning_json = serde_json::to_value(&warning)
        .map_err(|error| QualityError::new("quality.serialize_failed", error.to_string()))?;

    let mut records = vec![json!({
        "role": "system",
        "content": "The interrupted automatic quality revision was ended by the user. The current version remains unconfirmed.",
        "metadata": {
            "kind": "quality-warning",
            "qualityWarning": warning_json,
        }
    })];
    if let Some(candidate) = &pending.candidate {
        records.extend(settled_interrupted_candidate_records(
            snapshot, candidate, action,
        ));
    }
    let resolution_kind = match action {
        QualityDecisionAction::Accept => QualityResolutionKind::AcceptedByUser,
        QualityDecisionAction::Stop => QualityResolutionKind::StoppedByUser,
        QualityDecisionAction::Retry => unreachable!(),
    };
    records.push(resolution_record(&warning, resolution_kind)?);
    records.push(json!({
        "role": "system",
        "content": "",
        "metadata": {
            "kind": "quality-check-cleared",
            "warningId": warning.id,
        }
    }));
    SessionStore::open(root, session_id)?.append_many(records)?;
    Ok(match action {
        QualityDecisionAction::Accept => QualityDecisionSettlement::Accepted {
            warning_id: warning.id,
        },
        QualityDecisionAction::Stop => QualityDecisionSettlement::Stopped {
            warning_id: warning.id,
        },
        QualityDecisionAction::Retry => unreachable!(),
    })
}

fn interrupted_warning(
    pending: &DurableQualityState,
    last_event: Option<&QualityEvent>,
) -> Result<QualityWarning, QualityError> {
    let mut targets: Vec<QualityEventTarget> = last_event
        .map(|event| {
            event
                .targets
                .iter()
                .filter(|t| {
                    matches!(
                        t.status,
                        QualityTargetStatus::RewriteRequired | QualityTargetStatus::Warning
                    )
                })
                .cloned()
                .map(|mut t| {
                    t.status = QualityTargetStatus::Warning;
                    t
                })
                .collect()
        })
        .unwrap_or_default();

    if targets.is_empty() {
        let fallback_finding_ids = last_event
            .map(|e| e.finding_ids.clone())
            .unwrap_or_default();
        targets = pending
            .targets
            .iter()
            .map(|t| QualityEventTarget {
                id: t.id.clone(),
                kind: QualityTargetKind::ArtifactPostImage,
                path: Some(t.path.clone()),
                candidate_hash: t.post_image_hash.clone(),
                bytes: Some(t.bytes),
                status: QualityTargetStatus::Warning,
                finding_ids: fallback_finding_ids.clone(),
                findings: Vec::new(),
                warning_reason: None,
            })
            .collect();
    }
    if targets.is_empty()
        && let Some(event) = last_event
    {
        targets.push(QualityEventTarget {
            id: format!("assistant:{}", event.candidate_hash),
            kind: QualityTargetKind::AssistantResponse,
            path: None,
            candidate_hash: event.candidate_hash.clone(),
            bytes: None,
            status: QualityTargetStatus::Warning,
            finding_ids: event.finding_ids.clone(),
            findings: Vec::new(),
            warning_reason: None,
        });
    }
    let uuid = vesicle_permissions::new_uuid().map_err(|error| {
        QualityError::new(
            "quality.uuid_failed",
            format!("Generate warning id: {error}"),
        )
    })?;
    Ok(QualityWarning {
        id: format!("quality-warning_{uuid}"),
        guard: "anti-ai-flavor".into(),
        reason: QualityWarningReason::UserAbandoned,
        producer: pending.producer.clone(),
        attempt: pending.attempts,
        targets,
    })
}

fn settled_interrupted_candidate_records(
    snapshot: &Value,
    candidate: &QualityDecisionCandidate,
    action: QualityDecisionAction,
) -> Vec<Value> {
    let mut records = Vec::new();
    let recorded_assistant_calls = durable_assistant_call_ids(snapshot);
    let candidate_recorded = if !candidate.tool_calls.is_empty() {
        candidate
            .tool_calls
            .iter()
            .all(|call| recorded_assistant_calls.contains(call.id.as_str()))
    } else {
        snapshot["records"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|r| {
                r["role"] == "assistant"
                    && r["metadata"]["providerResponseId"].as_str() == Some(&candidate.response_id)
            })
    };
    if action == QualityDecisionAction::Accept
        && !candidate_recorded
        && (!candidate.content.trim().is_empty() || !candidate.tool_calls.is_empty())
    {
        records.push(assistant_candidate_record(candidate));
    }
    let answered = durable_answered_call_ids(snapshot);
    for call in &candidate.tool_calls {
        if answered.contains(call.id.as_str())
            || (action == QualityDecisionAction::Accept && is_deferred_interaction_call(&call.name))
        {
            continue;
        }
        let (kind, message) = if action == QualityDecisionAction::Accept {
            (
                "quality-decision-deferred-tool",
                "Tool was not executed while a quality decision was pending. Retry it after the interaction.",
            )
        } else {
            (
                "quality-decision-stopped-tool",
                "Quality decision stopped by the user.",
            )
        };
        records.push(json!({
            "role": "tool",
            "content": json!({ "ok": false, "result": message }).to_string(),
            "metadata": {
                "kind": kind,
                "name": call.name,
                "ok": false,
                "toolCallId": call.id,
            }
        }));
    }
    records
}

fn durable_assistant_call_ids(snapshot: &Value) -> BTreeSet<String> {
    snapshot["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["role"] == "assistant")
        .flat_map(|r| {
            r["metadata"]["toolCalls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|call| call["id"].as_str().map(str::to_owned))
        })
        .collect()
}

pub fn extract_prose_candidate(candidate_type: QualityCandidateType, content: &str) -> String {
    if candidate_type == QualityCandidateType::StageProse {
        return extract_stage_prose_candidate(content);
    }
    if !matches!(
        candidate_type,
        QualityCandidateType::RuntimeProse | QualityCandidateType::DyadCharacterResponse
    ) {
        return content.to_owned();
    }
    let sections = extract_part_three_sections(content);
    if sections.is_empty() {
        return if looks_like_structured_packet(content) {
            String::new()
        } else {
            content.to_owned()
        };
    }
    if candidate_type == QualityCandidateType::RuntimeProse {
        sections.last().cloned().unwrap_or_default()
    } else {
        sections.join("\n\n")
    }
}

fn extract_stage_prose_candidate(content: &str) -> String {
    let sections = extract_part_three_sections(content);
    if !sections.is_empty() {
        return sections.last().cloned().unwrap_or_default();
    }
    static IMPRESSION_RE: OnceLock<Regex> = OnceLock::new();
    let re = IMPRESSION_RE.get_or_init(|| {
        Regex::with_flags(r"^\s*\[Impression\][^\n]*(?:\n|$)", Flags::from("im"))
            .expect("impression regex")
    });
    if let Some(m) = re.find(content) {
        return content[m.end()..].trim().to_owned();
    }
    if looks_like_structured_packet(content) {
        String::new()
    } else {
        content.to_owned()
    }
}

fn looks_like_structured_packet(content: &str) -> bool {
    static PART12: OnceLock<Regex> = OnceLock::new();
    static NEURAL: OnceLock<Regex> = OnceLock::new();
    static HUD: OnceLock<Regex> = OnceLock::new();
    let part12 = PART12.get_or_init(|| {
        Regex::with_flags(r"^#{1,6}\s*Part\s*[12]\b", Flags::from("im")).expect("part12 regex")
    });
    let neural = NEURAL.get_or_init(|| {
        Regex::with_flags(r"\[!Neural Chain\]", Flags::from("i")).expect("neural regex")
    });
    let hud = HUD.get_or_init(|| {
        Regex::with_flags(
            r"^\s*\[(?:Beat|Tension|Char|Scene|Turn)(?:\]|:)",
            Flags::from("im"),
        )
        .expect("hud regex")
    });
    part12.find(content).is_some() || neural.find(content).is_some() || hud.find(content).is_some()
}

fn extract_part_three_sections(content: &str) -> Vec<String> {
    static PART3: OnceLock<Regex> = OnceLock::new();
    static NEXT_HEADING: OnceLock<Regex> = OnceLock::new();
    let part3 = PART3.get_or_init(|| {
        Regex::with_flags(r"^#{1,6}\s*Part\s*3\b[^\n]*\n", Flags::from("im")).expect("part3 regex")
    });
    let next_heading = NEXT_HEADING.get_or_init(|| {
        Regex::with_flags(r"^#{1,6}\s+", Flags::from("m")).expect("next heading regex")
    });
    part3
        .find_iter(content)
        .filter_map(|m| {
            let tail = &content[m.end()..];
            let body = match next_heading.find(tail) {
                Some(h) => &tail[..h.start()],
                None => tail,
            };
            let trimmed = body.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .collect()
}

fn decide_prose(
    mode: QualityMode,
    evaluation: &QualityEvaluation,
    state: &mut QualityRewriteState,
) -> QualityDecision {
    if mode == QualityMode::Observe {
        return if evaluation.findings.is_empty() {
            QualityDecision::Pass
        } else {
            QualityDecision::Observe
        };
    }
    if evaluation.blocking_findings.is_empty() {
        return QualityDecision::Pass;
    }
    if state.rejected_hashes.contains(&evaluation.candidate_hash)
        || state.attempts >= MAX_QUALITY_REWRITE_ATTEMPTS
    {
        return QualityDecision::Exhausted;
    }
    state
        .rejected_hashes
        .insert(evaluation.candidate_hash.clone());
    state.attempts += 1;
    QualityDecision::Rewrite
}

fn decide_targets(
    mode: QualityMode,
    targets: &mut [TargetEvaluation],
    state: &mut QualityRewriteState,
) -> QualityDecision {
    let any_finding = targets.iter().any(|t| !t.evaluation.findings.is_empty());
    if mode == QualityMode::Observe {
        return if any_finding {
            QualityDecision::Observe
        } else {
            QualityDecision::Pass
        };
    }
    let has_blocking = targets
        .iter()
        .any(|t| !t.evaluation.blocking_findings.is_empty());
    if !has_blocking {
        return QualityDecision::Pass;
    }
    let repeated = targets.iter().any(|t| {
        !t.evaluation.blocking_findings.is_empty()
            && t.target.rejected_hashes.contains(&t.target.post_image_hash)
    });
    if state.attempts >= MAX_QUALITY_REWRITE_ATTEMPTS || repeated {
        return QualityDecision::Exhausted;
    }
    for t in targets
        .iter_mut()
        .filter(|t| !t.evaluation.blocking_findings.is_empty())
    {
        t.target
            .rejected_hashes
            .insert(t.target.post_image_hash.clone());
    }
    state.attempts += 1;
    QualityDecision::Rewrite
}

fn aggregate_target_evaluations(targets: &[TargetEvaluation]) -> QualityEvaluation {
    let mut keys: Vec<String> = targets
        .iter()
        .map(|t| format!("{}\0{}", t.target.id, t.target.post_image_hash))
        .collect();
    keys.sort();
    let identity = keys.join("\0");
    let normalized_content = targets
        .iter()
        .map(|t| t.evaluation.normalized_content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let findings = targets
        .iter()
        .flat_map(|t| t.evaluation.findings.iter().cloned())
        .collect();
    let blocking_findings = targets
        .iter()
        .flat_map(|t| t.evaluation.blocking_findings.iter().cloned())
        .collect();
    let detector_status = if targets
        .iter()
        .any(|t| t.evaluation.detector_status == DetectorStatus::BudgetExhausted)
    {
        DetectorStatus::BudgetExhausted
    } else {
        DetectorStatus::Complete
    };
    let detector_ms = targets.iter().map(|t| t.evaluation.detector_ms).sum();
    QualityEvaluation {
        normalized_content,
        candidate_hash: sha256_hex(identity.as_bytes()),
        findings,
        blocking_findings,
        detector_status,
        detector_ms,
    }
}

fn quality_policy(
    mode: QualityMode,
    evaluation: &QualityEvaluation,
    decision: QualityDecision,
    inconclusive: bool,
) -> (QualityOutcome, QualityAction) {
    if decision == QualityDecision::Rewrite {
        return (QualityOutcome::RewriteRequired, QualityAction::Rewrite);
    }
    if decision == QualityDecision::Exhausted {
        return (QualityOutcome::Exhausted, QualityAction::AskUser);
    }
    if inconclusive {
        return (QualityOutcome::Inconclusive, QualityAction::Deliver);
    }
    if mode == QualityMode::Observe {
        return if evaluation.findings.is_empty() {
            (QualityOutcome::Clean, QualityAction::Deliver)
        } else {
            (QualityOutcome::Findings, QualityAction::Observe)
        };
    }
    if evaluation.findings.is_empty() {
        (QualityOutcome::Clean, QualityAction::Deliver)
    } else {
        (QualityOutcome::Findings, QualityAction::Deliver)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_quality_event(
    runtime: &QualityRuntimeContext,
    producer: &str,
    mode: QualityMode,
    attempt: usize,
    candidate_type: QualityCandidateType,
    evaluation: &QualityEvaluation,
    decision: QualityDecision,
    outcome: QualityOutcome,
    action: QualityAction,
    usage: Option<&ResponseUsage>,
    target_evaluations: Option<&[TargetEvaluation]>,
) -> QualityEvent {
    let targets = match target_evaluations {
        None => vec![build_event_target(
            format!("assistant:{}", evaluation.candidate_hash),
            QualityTargetKind::AssistantResponse,
            None,
            evaluation.candidate_hash.clone(),
            None,
            evaluation,
            decision,
            (evaluation.detector_status == DetectorStatus::BudgetExhausted)
                .then_some(QualityTargetWarningReason::DetectorBudgetExhausted),
        )],
        Some(items) => items
            .iter()
            .map(|item| {
                build_event_target(
                    item.target.id.clone(),
                    QualityTargetKind::ArtifactPostImage,
                    Some(item.target.path.clone()),
                    item.target.post_image_hash.clone(),
                    Some(item.target.bytes),
                    &item.evaluation,
                    decision,
                    item.warning_reason,
                )
            })
            .collect(),
    };
    let finding_ids = unique_finding_ids(&evaluation.findings, 32);
    QualityEvent {
        guard: "anti-ai-flavor".into(),
        pack_id: runtime.pack_id.clone(),
        pack_version: runtime.pack_version.clone(),
        manifest_sha256: runtime.manifest_sha256.clone(),
        rule_version: runtime.rule_manifest.version.clone(),
        rule_source_hash: runtime.rule_manifest.source_hash.clone(),
        producer: producer.to_owned(),
        candidate_type,
        candidate_hash: evaluation.candidate_hash.clone(),
        mode: quality_mode_str(mode).into(),
        attempt,
        outcome,
        action,
        policy_version: "quality-policy/v1".into(),
        targets,
        decision,
        finding_ids,
        detector_ms: (evaluation.detector_ms * 1_000.0).round() / 1_000.0,
        judge_ms: None,
        judge_status: None,
        judge_provider: None,
        judge_model: None,
        judge_request_count: None,
        judge_usage: None,
        experimental_judge: None,
        usage: usage.map(bounded_usage),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_event_target(
    id: String,
    kind: QualityTargetKind,
    path: Option<String>,
    candidate_hash: String,
    bytes: Option<usize>,
    evaluation: &QualityEvaluation,
    decision: QualityDecision,
    warning_reason: Option<QualityTargetWarningReason>,
) -> QualityEventTarget {
    let blocking = !evaluation.blocking_findings.is_empty();
    let status = if warning_reason.is_some() {
        QualityTargetStatus::Warning
    } else if blocking {
        if decision == QualityDecision::Exhausted {
            QualityTargetStatus::Warning
        } else {
            QualityTargetStatus::RewriteRequired
        }
    } else if !evaluation.findings.is_empty() {
        QualityTargetStatus::Findings
    } else {
        QualityTargetStatus::Clean
    };
    let findings = evaluation
        .findings
        .iter()
        .take(16)
        .map(|f| QualityFindingSummary {
            rule_id: f.rule_id.clone(),
            title: f.title.clone(),
            severity: f.severity.clone(),
            maturity: f.maturity,
            evidence: truncate_utf16(&f.evidence, 240),
            source: QualityFindingSource::Detector,
            confidence: None,
        })
        .collect();
    QualityEventTarget {
        id,
        kind,
        path,
        candidate_hash,
        bytes,
        status,
        finding_ids: unique_finding_ids(&evaluation.findings, 32),
        findings,
        warning_reason,
    }
}

pub(crate) fn truncate_utf16(text: &str, max_units: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max_units).collect();
    String::from_utf16_lossy(&units)
}

fn unique_finding_ids(findings: &[QualityFinding], limit: usize) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for f in findings {
        if seen.insert(f.rule_id.clone()) {
            out.push(f.rule_id.clone());
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

fn feedback_findings(findings: &[QualityFinding]) -> Vec<Value> {
    findings
        .iter()
        .take(16)
        .map(|f| {
            json!({
                "ruleId": f.rule_id,
                "evidence": f.evidence,
                "start": f.start,
                "end": f.end,
                "instruction": "Rewrite the affected prose while preserving facts, point of view, character logic, beats, required format, and target paths.",
            })
        })
        .collect()
}

fn mutation_content(call: &ToolCall) -> Option<String> {
    if !matches!(
        call.name.as_str(),
        "write_file" | "create_file" | "append_file" | "replace_in_file"
    ) {
        return None;
    }
    let args: Value = serde_json::from_str(&call.arguments).ok()?;
    ["content", "replacement", "newContent", "newText"]
        .into_iter()
        .find_map(|key| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|v| !v.trim().is_empty())
                .map(str::to_owned)
        })
}

fn is_scene_mutation(call: &ToolCall) -> bool {
    serde_json::from_str::<Value>(&call.arguments)
        .ok()
        .and_then(|args| args["path"].as_str().map(is_scene_file_path))
        .unwrap_or(false)
}

fn durable_answered_call_ids(snapshot: &Value) -> BTreeSet<String> {
    snapshot["records"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["role"] == "tool")
        .filter_map(|r| r["metadata"]["toolCallId"].as_str().map(str::to_owned))
        .collect()
}

fn is_deferred_interaction_call(name: &str) -> bool {
    matches!(
        name,
        "request_confirmation" | "ask_user_question" | "request_engine_switch"
    )
}

fn assistant_candidate_record(candidate: &QualityDecisionCandidate) -> Value {
    let mut meta = json!({ "providerResponseId": candidate.response_id });
    if let Some(rc) = &candidate.reasoning_content {
        meta["reasoningContent"] = json!(rc);
    }
    if let Some(tb) = &candidate.thinking_blocks {
        meta["thinkingBlocks"] = json!(tb);
    }
    if let Some(ws) = &candidate.web_search {
        meta["webSearch"] = ws.clone();
    }
    if let Some(ps) = &candidate.provider_state {
        meta["providerState"] = ps.clone();
    }
    if let Some(u) = &candidate.usage {
        meta["usage"] = json!(u);
    }
    if !candidate.tool_calls.is_empty() {
        meta["toolCalls"] = json!(candidate.tool_calls);
    }
    json!({
        "role": "assistant",
        "content": candidate.content,
        "metadata": meta,
    })
}

fn rejected_candidate_record(point: &QualityDecisionPoint) -> Value {
    let mut record = assistant_candidate_record(&point.candidate);
    record["metadata"]["kind"] = json!("quality-rejected-candidate");
    record["metadata"]["engine"] = json!(point.request.producer);
    record["metadata"]["warningId"] = json!(point.warning.id);
    record
}

fn resolution_record(
    warning: &QualityWarning,
    resolution: QualityResolutionKind,
) -> Result<Value, QualityError> {
    let payload = QualityResolution {
        warning_id: warning.id.clone(),
        resolution,
        target_ids: warning.targets.iter().map(|t| t.id.clone()).collect(),
    };
    let text = match resolution {
        QualityResolutionKind::AcceptedByUser => {
            "User chose to use the current version with its quality warning."
        }
        QualityResolutionKind::StoppedByUser => {
            "User stopped this quality revision without further provider work."
        }
        QualityResolutionKind::RevisedClean => "",
    };
    let res_json = serde_json::to_value(&payload)
        .map_err(|error| QualityError::new("quality.serialize_failed", error.to_string()))?;
    Ok(json!({
        "role": "system",
        "content": text,
        "metadata": {
            "kind": "quality-resolution",
            "qualityResolution": res_json,
        }
    }))
}

fn quality_warning_text(warning: &QualityWarning) -> String {
    let paths: Vec<&str> = warning
        .targets
        .iter()
        .filter_map(|t| t.path.as_deref())
        .collect();
    let findings: BTreeSet<&str> = warning
        .targets
        .iter()
        .flat_map(|t| t.finding_ids.iter().map(String::as_str))
        .collect();
    let mut parts = vec![format!(
        "Automatic quality revision is exhausted with {} blocking finding{}.",
        findings.len(),
        if findings.len() == 1 { "" } else { "s" }
    )];
    if !paths.is_empty() {
        parts.push(format!("Targets: {}.", paths.join(", ")));
    }
    let rules = if findings.is_empty() {
        "unknown".to_owned()
    } else {
        findings.into_iter().collect::<Vec<_>>().join(", ")
    };
    parts.push(format!("Rules: {rules}."));
    parts.push(
        "The current version has not been confirmed clean. Choose another revision, use it with the warning, or stop.".into(),
    );
    parts.join(" ")
}

fn quality_decision_feedback(point: &QualityDecisionPoint) -> String {
    let targets: Vec<Value> = point
        .warning
        .targets
        .iter()
        .map(|target| {
            let mut obj = json!({
                "targetId": target.id,
                "findings": target.findings.iter().map(|f| json!({
                    "ruleId": f.rule_id,
                    "evidence": f.evidence,
                    "instruction": "Rewrite the affected prose while preserving facts, point of view, character logic, beats, required format, and target paths.",
                })).collect::<Vec<_>>(),
            });
            if let Some(path) = &target.path {
                obj["path"] = json!(path);
            }
            obj
        })
        .collect();
    json!({
        "category": "quality_rewrite_required",
        "guard": "anti-ai-flavor",
        "userAuthorizedAttempt": point.quality_state.attempts + 1,
        "targets": targets,
    })
    .to_string()
}
