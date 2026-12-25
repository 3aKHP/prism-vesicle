use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::{
    MessageRole, ModelRef, ProviderAdapter, ProviderStreamEvent, ResponseUsage, VesicleMessage,
    VesicleRequest, VesicleResponse,
};
use vesicle_compact::GenerationDefaults;

use crate::{
    guard::{BoundQualityEvaluation, MAX_QUALITY_REWRITE_ATTEMPTS, truncate_utf16},
    settings::ExperimentalQualityMode,
    types::{
        ExperimentalQualityProfileSnapshot, QualityAction, QualityCandidateType, QualityDecision,
        QualityError, QualityFinding, QualityFindingSource, QualityFindingSummary,
        QualityJudgeContract, QualityJudgeRule, QualityJudgeStatus, QualityOutcome,
        QualityRewriteState, QualityRuntimeContext, QualityTargetKind, QualityTargetStatus,
        QualityTargetWarningReason, bounded_usage,
    },
};

pub const MAX_QUALITY_JUDGE_CODE_UNITS: usize = 30_000;
pub const MAX_QUALITY_JUDGE_OUTPUT_TOKENS: u64 = 2_048;
pub const DEFAULT_QUALITY_JUDGE_TIMEOUT_MS: u32 = 15_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityJudgeVerdict {
    Pass,
    Rewrite,
}

#[derive(Clone, Debug, PartialEq)]
pub struct QualityJudgeParsedResult {
    pub verdict: QualityJudgeVerdict,
    pub confidence: f64,
    pub findings: Vec<QualityFinding>,
}

#[derive(Clone, Debug)]
pub struct QualityJudgeRunResult {
    pub status: QualityJudgeStatus,
    pub findings: Vec<QualityFinding>,
    pub duration_ms: f64,
    pub request_count: usize,
    pub usage: Option<ResponseUsage>,
}

/// Opt-in experimental Judge configuration and explicit confirmation gate.
#[derive(Clone, Debug)]
pub struct ExperimentalJudgeConfig {
    pub mode: ExperimentalQualityMode,
    /// Must be explicitly `true` to allow `mode == Rewrite` to promote Judge findings
    /// into blocking rewrites (mirrors the red two-stage confirmation panel in `/quality`).
    pub rewrite_confirmed: bool,
    pub provider_id: String,
    pub model_id: String,
    pub protocol: String,
    pub judge_timeout_ms: u32,
    pub config_identity: String,
    pub temperature_supported: bool,
    pub reasoning_tier_supported: bool,
}

impl ExperimentalJudgeConfig {
    pub fn snapshot(&self) -> ExperimentalQualityProfileSnapshot {
        ExperimentalQualityProfileSnapshot {
            mode: self.mode.as_str().to_owned(),
            provider_id: self.provider_id.clone(),
            model_id: self.model_id.clone(),
            protocol: self.protocol.clone(),
            judge_timeout_ms: self.judge_timeout_ms,
            config_identity: self.config_identity.clone(),
        }
    }
}

pub struct QualityJudgeRequestOptions<'a> {
    pub provider_id: &'a str,
    pub model: &'a str,
    pub contract: &'a QualityJudgeContract,
    pub candidate_type: QualityCandidateType,
    pub target_kind: QualityTargetKind,
    pub content: &'a str,
    pub timeout_ms: Option<u32>,
    pub temperature_supported: Option<bool>,
    pub reasoning_tier_supported: Option<bool>,
}

/// Verify opt-in & confirmation gate before invoking the Semantic Judge.
pub fn validate_experimental_judge_gate(
    runtime: &QualityRuntimeContext,
    config: &ExperimentalJudgeConfig,
) -> Result<(), QualityError> {
    if config.mode == ExperimentalQualityMode::Off {
        return Err(QualityError::new(
            "quality.judge_disabled",
            "Experimental Semantic Judge is disabled (mode: off).",
        ));
    }
    if runtime.judge.is_none() {
        return Err(QualityError::new(
            "quality.judge_unavailable",
            "Experimental Semantic Judge cannot run because the active Harness has no Judge contract.",
        ));
    }
    if config.mode == ExperimentalQualityMode::Rewrite && !config.rewrite_confirmed {
        return Err(QualityError::new(
            "quality.judge_confirmation_required",
            "Experimental Semantic Judge rewrite mode requires explicit confirmation.",
        ));
    }
    Ok(())
}

/// Run the Semantic Judge against a passing Runtime/Stage evaluation when explicitly opted in.
pub fn observe_bound_quality_with_judge(
    result: &mut BoundQualityEvaluation,
    runtime: &QualityRuntimeContext,
    config: &ExperimentalJudgeConfig,
    provider: &mut dyn ProviderAdapter,
    state: &mut QualityRewriteState,
) -> Result<(), QualityError> {
    validate_experimental_judge_gate(runtime, config)?;
    let Some(contract) = runtime.judge.as_ref() else {
        return Ok(());
    };
    if !matches!(result.candidate.producer.as_str(), "runtime" | "stage")
        || result.decision != QualityDecision::Pass
    {
        return Ok(());
    }

    let candidates: Vec<(String, QualityTargetKind, QualityCandidateType, String)> =
        match &result.target_evaluations {
            Some(target_evals) => target_evals
                .iter()
                .map(|t| {
                    (
                        t.target.id.clone(),
                        QualityTargetKind::ArtifactPostImage,
                        t.candidate.candidate_type,
                        t.evaluation.normalized_content.clone(),
                    )
                })
                .collect(),
            None => result
                .assessments
                .first()
                .map(|first| {
                    vec![(
                        first.target_id.clone(),
                        QualityTargetKind::AssistantResponse,
                        result.candidate.candidate_type,
                        result.evaluation.normalized_content.clone(),
                    )]
                })
                .unwrap_or_default(),
        }
        .into_iter()
        .filter(|(target_id, _, _, _)| {
            result
                .event
                .targets
                .iter()
                .find(|t| t.id == *target_id)
                .is_none_or(|t| t.warning_reason.is_none())
        })
        .collect();

    if candidates.is_empty() {
        return Ok(());
    }

    let mut judge_ms = 0.0;
    let mut judge_request_count = 0usize;
    let mut judge_usage: Option<ResponseUsage> = None;
    let mut statuses = Vec::with_capacity(candidates.len());

    for (target_id, target_kind, candidate_type, content) in &candidates {
        let oversize = content.encode_utf16().count() > MAX_QUALITY_JUDGE_CODE_UNITS;
        let judged = run_quality_judge(
            provider,
            &QualityJudgeRequestOptions {
                provider_id: &config.provider_id,
                model: &config.model_id,
                contract,
                candidate_type: *candidate_type,
                target_kind: *target_kind,
                content,
                timeout_ms: Some(config.judge_timeout_ms),
                temperature_supported: Some(config.temperature_supported),
                reasoning_tier_supported: Some(config.reasoning_tier_supported),
            },
        );
        statuses.push(judged.status);
        judge_ms += judged.duration_ms;
        judge_request_count += judged.request_count;
        judge_usage = add_usage(judge_usage, judged.usage.as_ref());

        if let Some(assessment) = result
            .assessments
            .iter_mut()
            .find(|a| a.target_id == *target_id)
        {
            assessment.judge_status = judged.status;
            assessment.judge_findings = judged.findings.clone();
        }
        if let Some(target) = result.event.targets.iter_mut().find(|t| t.id == *target_id) {
            if judged.status == QualityJudgeStatus::Valid {
                for f in &judged.findings {
                    if target.findings.len() < 16 {
                        target.findings.push(summary_for_event(f));
                    }
                    if !target.finding_ids.contains(&f.rule_id) && target.finding_ids.len() < 32 {
                        target.finding_ids.push(f.rule_id.clone());
                    }
                }
                if !judged.findings.is_empty() && target.status == QualityTargetStatus::Clean {
                    target.status = QualityTargetStatus::Findings;
                }
            } else {
                target.status = QualityTargetStatus::Warning;
                target.warning_reason = Some(judge_warning_reason(judged.status, oversize));
            }
        }
    }

    let judge_status = aggregate_judge_status(&statuses);
    result.event.judge_ms = Some((judge_ms * 1_000.0).round() / 1_000.0);
    result.event.judge_status = Some(judge_status);
    result.event.judge_provider = Some(config.provider_id.clone());
    result.event.judge_model = Some(config.model_id.clone());
    result.event.judge_request_count = Some(judge_request_count);
    result.event.experimental_judge = Some(config.snapshot());
    result.event.judge_usage = judge_usage.as_ref().map(bounded_usage);
    result.event.finding_ids = collect_target_finding_ids(&result.event.targets);

    let any_judge_finding = result
        .assessments
        .iter()
        .any(|a| !a.judge_findings.is_empty());

    if judge_status != QualityJudgeStatus::Valid {
        result.outcome = QualityOutcome::Inconclusive;
        result.action = QualityAction::Deliver;
    } else if config.mode == ExperimentalQualityMode::Rewrite && any_judge_finding {
        promote_experimental_rewrite(result, state);
    } else if result.outcome != QualityOutcome::Inconclusive && any_judge_finding {
        result.outcome = QualityOutcome::Findings;
        result.action = QualityAction::Observe;
    }
    result.event.outcome = result.outcome;
    result.event.action = result.action;
    Ok(())
}

/// Execute one tool-free, bounded Semantic Judge evaluation against any `ProviderAdapter`,
/// allowing at most one format-repair round on malformed JSON output.
pub fn run_quality_judge(
    provider: &mut dyn ProviderAdapter,
    options: &QualityJudgeRequestOptions<'_>,
) -> QualityJudgeRunResult {
    let started = Instant::now();
    if options.content.encode_utf16().count() > MAX_QUALITY_JUDGE_CODE_UNITS {
        return QualityJudgeRunResult {
            status: QualityJudgeStatus::Unavailable,
            findings: Vec::new(),
            duration_ms: elapsed_ms(started),
            request_count: 0,
            usage: None,
        };
    }

    let timeout_ms = options
        .timeout_ms
        .unwrap_or(DEFAULT_QUALITY_JUDGE_TIMEOUT_MS);
    let deadline = Duration::from_millis(u64::from(timeout_ms));

    let system = vec![judge_system_prompt(options.contract)];
    let model = ModelRef {
        provider: options.provider_id.to_owned(),
        model: options.model.to_owned(),
    };
    // S3 Slice 9 hook: `vesicle_compact::GenerationDefaults` currently carries `temperature` and
    // `max_tokens`. Once `reasoning_tier` is added to `GenerationDefaults`, wire
    // `options.reasoning_tier_supported == Some(true)` -> `reasoningTier: "off"` here.
    let _reasoning_tier_supported = options.reasoning_tier_supported;
    let generation = GenerationDefaults {
        temperature: (options.temperature_supported != Some(false)).then_some(0.0),
        max_tokens: Some(MAX_QUALITY_JUDGE_OUTPUT_TOKENS as f64),
    };

    let mut request_count = 0usize;
    let mut usage: Option<ResponseUsage> = None;

    let first_prompt = first_judge_prompt(options);
    let first_id = judge_request_id();
    let first_messages = vec![user_message(first_prompt)];
    let first_request = VesicleRequest {
        id: &first_id,
        model: &model,
        system: &system,
        messages: &first_messages,
        tools: &[],
        generation: Some(generation),
    };

    request_count += 1;
    let first_response = match complete_judge_request(provider, &first_request) {
        Ok(resp) => resp,
        Err(error) => {
            return QualityJudgeRunResult {
                status: classify_transport_error(&error, Some(timeout_ms), started),
                findings: Vec::new(),
                duration_ms: elapsed_ms(started),
                request_count,
                usage,
            };
        }
    };
    usage = add_usage(usage, first_response.usage.as_ref());

    if let Ok(content) = assert_tool_free_response(&first_response)
        && let Ok(parsed) =
            parse_quality_judge_response(content, options.content, &options.contract.rules)
    {
        return QualityJudgeRunResult {
            status: QualityJudgeStatus::Valid,
            findings: parsed.findings,
            duration_ms: elapsed_ms(started),
            request_count,
            usage,
        };
    }

    // Enforce the shared evaluation deadline before issuing the format-repair round.
    if started.elapsed() >= deadline {
        return QualityJudgeRunResult {
            status: QualityJudgeStatus::TimedOut,
            findings: Vec::new(),
            duration_ms: elapsed_ms(started),
            request_count,
            usage,
        };
    }

    // One bounded format-repair attempt.
    let repair_prompt = repair_judge_prompt(options, &first_response.content);
    let repair_id = judge_request_id();
    let repair_messages = vec![user_message(repair_prompt)];
    let repair_request = VesicleRequest {
        id: &repair_id,
        model: &model,
        system: &system,
        messages: &repair_messages,
        tools: &[],
        generation: Some(generation),
    };

    request_count += 1;
    let repaired_response = match complete_judge_request(provider, &repair_request) {
        Ok(resp) => resp,
        Err(error) => {
            return QualityJudgeRunResult {
                status: classify_transport_error(&error, Some(timeout_ms), started),
                findings: Vec::new(),
                duration_ms: elapsed_ms(started),
                request_count,
                usage,
            };
        }
    };
    usage = add_usage(usage, repaired_response.usage.as_ref());

    match assert_tool_free_response(&repaired_response).and_then(|content| {
        parse_quality_judge_response(content, options.content, &options.contract.rules)
    }) {
        Ok(parsed) => QualityJudgeRunResult {
            status: QualityJudgeStatus::Valid,
            findings: parsed.findings,
            duration_ms: elapsed_ms(started),
            request_count,
            usage,
        },
        Err(_) => QualityJudgeRunResult {
            status: QualityJudgeStatus::Invalid,
            findings: Vec::new(),
            duration_ms: elapsed_ms(started),
            request_count,
            usage,
        },
    }
}

pub fn parse_quality_judge_response(
    content: &str,
    candidate: &str,
    rules: &[QualityJudgeRule],
) -> Result<QualityJudgeParsedResult, QualityError> {
    let value: Value = serde_json::from_str(content.trim()).map_err(|error| {
        QualityError::new(
            "quality.judge_invalid_json",
            format!("Semantic Judge response is not strict JSON: {error}"),
        )
    })?;
    let root = strict_object(
        &value,
        "Semantic Judge result",
        &["schema", "verdict", "confidence", "findings"],
    )?;
    if root["schema"] != "quality-judge-result/v1" {
        return Err(QualityError::new(
            "quality.judge_unsupported_schema",
            "Semantic Judge result schema is unsupported.",
        ));
    }
    let verdict = match root["verdict"].as_str() {
        Some("pass") => QualityJudgeVerdict::Pass,
        Some("rewrite") => QualityJudgeVerdict::Rewrite,
        _ => {
            return Err(QualityError::new(
                "quality.judge_invalid_verdict",
                "Semantic Judge verdict is invalid.",
            ));
        }
    };
    let confidence = bounded_number(&root["confidence"], "Semantic Judge confidence")?;
    let findings_raw = root["findings"].as_array().ok_or_else(|| {
        QualityError::new(
            "quality.judge_invalid_findings",
            "Semantic Judge findings must be a list.",
        )
    })?;
    if (verdict == QualityJudgeVerdict::Pass && !findings_raw.is_empty())
        || (verdict == QualityJudgeVerdict::Rewrite && findings_raw.is_empty())
    {
        return Err(QualityError::new(
            "quality.judge_verdict_mismatch",
            "Semantic Judge verdict does not match its findings.",
        ));
    }

    let by_id: BTreeMap<&str, &QualityJudgeRule> =
        rules.iter().map(|rule| (rule.id.as_str(), rule)).collect();
    let mut seen_rule_ids = BTreeSet::new();
    let mut findings = Vec::with_capacity(findings_raw.len());

    for (index, item) in findings_raw.iter().enumerate() {
        let label = format!("Semantic Judge finding {}", index + 1);
        let obj = strict_object(
            item,
            &label,
            &[
                "ruleId",
                "evidence",
                "confidence",
                "explanation",
                "rewriteInstruction",
            ],
        )?;
        let rule_id = nonempty_string(&obj["ruleId"], &format!("{label} ruleId"))?;
        let Some(rule) = by_id.get(rule_id.as_str()) else {
            return Err(QualityError::new(
                "quality.judge_unknown_rule",
                format!("{label} references unknown rule {rule_id}."),
            ));
        };
        if !seen_rule_ids.insert(rule_id.clone()) {
            return Err(QualityError::new(
                "quality.judge_duplicate_rule",
                format!("{label} duplicates rule {rule_id}."),
            ));
        }
        let evidence = nonempty_string(&obj["evidence"], &format!("{label} evidence"))?;
        let evidence_code_points = evidence.chars().count();
        let max_allowed = rule.evidence.max_code_points.min(240);
        if evidence_code_points < rule.evidence.min_code_points
            || evidence_code_points > max_allowed
        {
            return Err(QualityError::new(
                "quality.judge_invalid_evidence",
                format!("{label} evidence is outside the rule bounds."),
            ));
        }
        let Some(byte_start) = candidate.find(&evidence) else {
            return Err(QualityError::new(
                "quality.judge_missing_evidence",
                format!("{label} evidence is not an exact candidate substring."),
            ));
        };
        // UTF-16 code-unit offsets matching JS `candidate.indexOf(evidence)` / `evidence.length`.
        let start = candidate[..byte_start].encode_utf16().count();
        let end = start + evidence.encode_utf16().count();
        findings.push(QualityFinding {
            rule_id,
            title: rule.title.clone(),
            severity: rule.severity.clone(),
            maturity: rule.maturity,
            start,
            end,
            evidence,
            source: Some(QualityFindingSource::Judge),
            confidence: Some(bounded_number(
                &obj["confidence"],
                &format!("{label} confidence"),
            )?),
            explanation: Some(bounded_string(
                &obj["explanation"],
                &format!("{label} explanation"),
                500,
            )?),
            rewrite_instruction: Some(bounded_string(
                &obj["rewriteInstruction"],
                &format!("{label} rewriteInstruction"),
                500,
            )?),
            metric: None,
        });
    }

    Ok(QualityJudgeParsedResult {
        verdict,
        confidence,
        findings,
    })
}

fn promote_experimental_rewrite(
    result: &mut BoundQualityEvaluation,
    state: &mut QualityRewriteState,
) {
    let blocked_ids: BTreeSet<String> = result
        .assessments
        .iter()
        .filter(|a| !a.judge_findings.is_empty())
        .map(|a| a.target_id.clone())
        .collect();

    for assessment in &result.assessments {
        if assessment.judge_findings.is_empty() {
            continue;
        }
        if let Some(target_evals) = result.target_evaluations.as_mut()
            && let Some(te) = target_evals
                .iter_mut()
                .find(|t| t.target.id == assessment.target_id)
        {
            te.evaluation
                .findings
                .extend(assessment.judge_findings.iter().cloned());
            te.evaluation
                .blocking_findings
                .extend(assessment.judge_findings.iter().cloned());
        }
    }
    let all_judge_findings: Vec<QualityFinding> = result
        .assessments
        .iter()
        .flat_map(|a| a.judge_findings.iter().cloned())
        .collect();
    result
        .evaluation
        .findings
        .extend(all_judge_findings.iter().cloned());
    result.evaluation.blocking_findings = all_judge_findings;

    let repeated = match &result.target_evaluations {
        Some(target_evals) => target_evals.iter().any(|t| {
            blocked_ids.contains(&t.target.id)
                && t.target.rejected_hashes.contains(&t.target.post_image_hash)
        }),
        None => state
            .rejected_hashes
            .contains(&result.evaluation.candidate_hash),
    };

    if repeated || state.attempts >= MAX_QUALITY_REWRITE_ATTEMPTS {
        result.decision = QualityDecision::Exhausted;
        result.outcome = QualityOutcome::Exhausted;
        result.action = QualityAction::AskUser;
    } else {
        if let Some(target_evals) = result.target_evaluations.as_mut() {
            for te in target_evals
                .iter_mut()
                .filter(|t| blocked_ids.contains(&t.target.id))
            {
                te.target
                    .rejected_hashes
                    .insert(te.target.post_image_hash.clone());
                if let Some(st) = state.targets.iter_mut().find(|t| t.id == te.target.id) {
                    st.rejected_hashes = te.target.rejected_hashes.clone();
                }
            }
        } else {
            state
                .rejected_hashes
                .insert(result.evaluation.candidate_hash.clone());
        }
        state.attempts += 1;
        result.decision = QualityDecision::Rewrite;
        result.outcome = QualityOutcome::RewriteRequired;
        result.action = QualityAction::Rewrite;
    }

    for target in &mut result.event.targets {
        if blocked_ids.contains(&target.id) && target.warning_reason.is_none() {
            target.status = if result.decision == QualityDecision::Exhausted {
                QualityTargetStatus::Warning
            } else {
                QualityTargetStatus::RewriteRequired
            };
        }
    }
    result.event.decision = result.decision;
    result.event.outcome = result.outcome;
    result.event.action = result.action;
    result.event.finding_ids = collect_target_finding_ids(&result.event.targets);
}

fn complete_judge_request(
    provider: &mut dyn ProviderAdapter,
    request: &VesicleRequest<'_>,
) -> Result<VesicleResponse, String> {
    if let Some(stream) = provider.stream(request) {
        let mut final_response = None;
        for item in stream {
            let event = item?;
            if let ProviderStreamEvent::Complete { response, .. } = event {
                final_response = Some(*response);
            }
        }
        final_response
            .ok_or_else(|| "Semantic Judge provider stream ended without a final response.".into())
    } else {
        provider.complete(request)
    }
}

fn assert_tool_free_response(response: &VesicleResponse) -> Result<&str, QualityError> {
    if !response.tool_calls.is_empty() {
        return Err(QualityError::new(
            "quality.judge_tool_call",
            "Semantic Judge attempted to call a tool.",
        ));
    }
    Ok(&response.content)
}

fn judge_system_prompt(contract: &QualityJudgeContract) -> String {
    [
        contract.rubric.trim(),
        "",
        "The following output contract is authoritative and overrides any older JSON example in the rubric.",
        "Return exactly one JSON object with no Markdown fence and these exact keys:",
        r#"{"schema":"quality-judge-result/v1","verdict":"pass|rewrite","confidence":0.0,"findings":[{"ruleId":"known-rule-id","evidence":"exact candidate substring","confidence":0.0,"explanation":"short reason","rewriteInstruction":"short direction"}]}"#,
        "Use verdict pass with an empty findings list. Use verdict rewrite with one or more findings.",
        "Never call tools and never claim whether the text was written by AI or a human.",
    ]
    .join("\n")
}

fn first_judge_prompt(options: &QualityJudgeRequestOptions<'_>) -> String {
    json!({
        "task": "Assess only the candidate prose against the verified rubric and return the exact JSON contract.",
        "target": {
            "candidateType": options.candidate_type,
            "kind": options.target_kind,
        },
        "candidate": options.content,
    })
    .to_string()
}

fn repair_judge_prompt(options: &QualityJudgeRequestOptions<'_>, invalid_response: &str) -> String {
    json!({
        "task": "Repair the prior response into the exact JSON contract. Reassess if needed. Return JSON only.",
        "target": {
            "candidateType": options.candidate_type,
            "kind": options.target_kind,
        },
        "candidate": options.content,
        "priorInvalidResponse": truncate_utf16(invalid_response, 16_384),
    })
    .to_string()
}

fn user_message(content: String) -> VesicleMessage {
    VesicleMessage {
        role: MessageRole::User,
        content,
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: None,
    }
}

fn judge_request_id() -> String {
    let suffix = vesicle_permissions::new_uuid().unwrap_or_else(|_| "0".into());
    format!("quality-judge_{suffix}")
}

fn classify_transport_error(
    error: &str,
    timeout_ms: Option<u32>,
    started: Instant,
) -> QualityJudgeStatus {
    let lower = error.to_ascii_lowercase();
    if lower.contains("timeout")
        || lower.contains("timed out")
        || timeout_ms.is_some_and(|ms| started.elapsed().as_millis() >= u128::from(ms))
    {
        QualityJudgeStatus::TimedOut
    } else {
        QualityJudgeStatus::Unavailable
    }
}

fn summary_for_event(finding: &QualityFinding) -> QualityFindingSummary {
    QualityFindingSummary {
        rule_id: finding.rule_id.clone(),
        title: finding.title.clone(),
        severity: finding.severity.clone(),
        maturity: finding.maturity,
        evidence: truncate_utf16(&finding.evidence, 240),
        source: QualityFindingSource::Judge,
        confidence: finding.confidence,
    }
}

fn collect_target_finding_ids(targets: &[crate::types::QualityEventTarget]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for target in targets {
        for id in &target.finding_ids {
            if seen.insert(id.clone()) {
                out.push(id.clone());
                if out.len() >= 32 {
                    return out;
                }
            }
        }
    }
    out
}

fn aggregate_judge_status(statuses: &[QualityJudgeStatus]) -> QualityJudgeStatus {
    for status in [
        QualityJudgeStatus::TimedOut,
        QualityJudgeStatus::Invalid,
        QualityJudgeStatus::Unavailable,
    ] {
        if statuses.contains(&status) {
            return status;
        }
    }
    if statuses.is_empty() {
        QualityJudgeStatus::NotRun
    } else {
        QualityJudgeStatus::Valid
    }
}

fn judge_warning_reason(status: QualityJudgeStatus, oversize: bool) -> QualityTargetWarningReason {
    if oversize {
        QualityTargetWarningReason::TargetOversize
    } else if status == QualityJudgeStatus::TimedOut {
        QualityTargetWarningReason::JudgeTimeout
    } else if status == QualityJudgeStatus::Invalid {
        QualityTargetWarningReason::JudgeInvalid
    } else {
        QualityTargetWarningReason::JudgeUnavailable
    }
}

fn add_usage(
    current: Option<ResponseUsage>,
    next: Option<&ResponseUsage>,
) -> Option<ResponseUsage> {
    let Some(next) = next else {
        return current;
    };
    let mut acc = current.unwrap_or_default();
    let add = |slot: &mut Option<f64>, val: Option<f64>| {
        if let Some(v) = val.filter(|v| v.is_finite()) {
            *slot = Some(slot.unwrap_or(0.0) + v);
        }
    };
    add(&mut acc.context_input_tokens, next.context_input_tokens);
    add(&mut acc.input_tokens, next.input_tokens);
    add(&mut acc.output_tokens, next.output_tokens);
    add(&mut acc.total_tokens, next.total_tokens);
    add(
        &mut acc.cache_read_input_tokens,
        next.cache_read_input_tokens,
    );
    add(
        &mut acc.cache_write_input_tokens,
        next.cache_write_input_tokens,
    );
    add(&mut acc.cache_hit_input_tokens, next.cache_hit_input_tokens);
    add(
        &mut acc.cache_miss_input_tokens,
        next.cache_miss_input_tokens,
    );
    add(&mut acc.reasoning_tokens, next.reasoning_tokens);
    add(&mut acc.effective_tokens, next.effective_tokens);
    Some(acc)
}

fn strict_object<'a>(
    value: &'a Value,
    label: &str,
    keys: &[&str],
) -> Result<&'a Map<String, Value>, QualityError> {
    let raw = value.as_object().ok_or_else(|| {
        QualityError::new(
            "quality.judge_invalid",
            format!("{label} must be an object."),
        )
    })?;
    if let Some(extra) = raw.keys().find(|k| !keys.contains(&k.as_str())) {
        return Err(QualityError::new(
            "quality.judge_unknown_field",
            format!("{label} contains unknown field {extra}."),
        ));
    }
    for key in keys {
        if !raw.contains_key(*key) {
            return Err(QualityError::new(
                "quality.judge_missing_field",
                format!("{label} is missing {key}."),
            ));
        }
    }
    Ok(raw)
}

fn nonempty_string(value: &Value, label: &str) -> Result<String, QualityError> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            QualityError::new(
                "quality.judge_invalid",
                format!("{label} must be a non-empty string."),
            )
        })
}

fn bounded_string(value: &Value, label: &str, max_len: usize) -> Result<String, QualityError> {
    let text = nonempty_string(value, label)?;
    if text.encode_utf16().count() > max_len {
        return Err(QualityError::new(
            "quality.judge_invalid",
            format!("{label} is too long."),
        ));
    }
    Ok(text)
}

fn bounded_number(value: &Value, label: &str) -> Result<f64, QualityError> {
    value
        .as_f64()
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
        .ok_or_else(|| {
            QualityError::new(
                "quality.judge_invalid",
                format!("{label} must be between 0 and 1."),
            )
        })
}

fn elapsed_ms(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1_000_000.0).round() / 1_000.0
}
