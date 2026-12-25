//! Output Quality Guard, Semantic Judge, Benchmark Runner, and Live Session Title Generation.

pub mod benchmark;
pub mod detector;
pub mod guard;
pub mod judge;
pub mod loader;
pub mod metrics;
pub mod policy;
pub mod settings;
pub mod targets;
pub mod title_gen;
pub mod types;

pub use benchmark::{
    QualityBenchmarkCase, QualityBenchmarkCharge, QualityBenchmarkEarlyStop,
    QualityBenchmarkEvalResult, QualityBenchmarkEvaluation, QualityBenchmarkGoNoGo,
    QualityBenchmarkIdentity, QualityBenchmarkMetric, QualityBenchmarkModel,
    QualityBenchmarkModelRef, QualityBenchmarkPlan, QualityBenchmarkPlanModel,
    QualityBenchmarkPolicy, QualityBenchmarkPricing, QualityBenchmarkRunResult,
    QualityBenchmarkSlice, QualityBenchmarkStopped, RunQualityBenchmarkOptions,
    parse_benchmark_corpus, parse_benchmark_plan, quality_benchmark_report,
    read_benchmark_evaluations, run_quality_benchmark,
};
pub use detector::{evaluate_quality_candidate, normalize_candidate};
pub use guard::{
    BoundQualityEvaluation, MAX_QUALITY_REWRITE_ATTEMPTS, PendingQualityRecovery,
    QualityDecisionSettlement, TargetEvaluation, build_durable_quality_state,
    evaluate_bound_quality, evaluate_bound_quality_targets, extract_prose_candidate,
    is_quality_boundary, pause_for_quality_decision, quality_candidate_parts,
    quality_decision_candidate, quality_mode_for_agent, quality_mode_for_engine,
    quality_mutation_parts, quality_mutation_parts_for_producer, quality_rewrite_feedback,
    record_pending_quality_check, record_quality_event, record_rejected_quality_round,
    recover_pending_quality, settle_quality_decision, should_buffer_quality_output,
    verify_quality_retry_identity,
};
pub use judge::{
    DEFAULT_QUALITY_JUDGE_TIMEOUT_MS, ExperimentalJudgeConfig, MAX_QUALITY_JUDGE_CODE_UNITS,
    MAX_QUALITY_JUDGE_OUTPUT_TOKENS, QualityJudgeParsedResult, QualityJudgeRequestOptions,
    QualityJudgeRunResult, QualityJudgeVerdict, observe_bound_quality_with_judge,
    parse_quality_judge_response, run_quality_judge, validate_experimental_judge_gate,
};
pub use loader::{
    load_quality_runtime_from_module_dir, load_quality_runtime_from_pack, parse_detector_rules,
    parse_judge_rules, parse_rule_pack_manifest, parse_semantic_rewrite_policy,
};
pub use metrics::{
    DOCUMENT_METRIC_SIGNALS, QUALITY_METRIC_SIGNALS, is_document_metric_signal,
    is_quality_metric_signal,
};
pub use policy::{
    QualitySemanticRewritePolicyEvaluation, SemanticRewritePolicyDecision,
    evaluate_semantic_rewrite_policy,
};
pub use settings::{
    DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ExperimentalQualityMode, ExperimentalQualitySettings,
    ExperimentalQualitySettingsInput, MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS,
    MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ProviderIdentityInput, load_experimental_quality_settings,
    parse_experimental_quality_settings, quality_settings_path,
    render_experimental_quality_settings, resolved_profile_identity,
    write_experimental_quality_settings,
};
pub use targets::{
    MAX_QUALITY_ARTIFACT_BYTES, durable_quality_targets, hydrate_quality_targets,
    is_quality_artifact_mutation_call, quality_artifact_target_from_event,
    quality_candidate_type_for_producer, read_quality_artifact_targets,
    upsert_quality_artifact_target,
};
pub use title_gen::{
    LiveTitleOutcome, TITLE_MAX_DISPLAY_WIDTH, TitleGenerationResult, generate_session_title,
    maybe_generate_session_title, title_prompt,
};
pub use types::{
    DetectorStatus, DurableQualityArtifactTarget, DurableQualityState,
    ExperimentalQualityProfileSnapshot, PolicyActivation, QualityAction, QualityArtifactOperation,
    QualityArtifactReadResult, QualityArtifactTarget, QualityAssessment, QualityCalibration,
    QualityCandidate, QualityCandidateType, QualityDecision, QualityDecisionAction,
    QualityDecisionCandidate, QualityDecisionPhase, QualityDecisionPoint, QualityDecisionReason,
    QualityDecisionRequest, QualityDecisionTargetRef, QualityDetectorRule, QualityError,
    QualityEvaluation, QualityEvent, QualityEventTarget, QualityFinding, QualityFindingMetric,
    QualityFindingSource, QualityFindingSummary, QualityJudgeContract, QualityJudgeEvidence,
    QualityJudgeRule, QualityJudgeStatus, QualityMatcher, QualityMaturity, QualityMetric,
    QualityMetricOperator, QualityMetricPattern, QualityMetricSignal, QualityOutcome,
    QualityPreprocessing, QualityProjectionCounts, QualityProtectedRange, QualityResolution,
    QualityResolutionKind, QualityRewriteState, QualityRulePackManifest, QualityRuntimeContext,
    QualitySemanticRewriteModelScope, QualitySemanticRewritePolicy, QualityTargetKind,
    QualityTargetStatus, QualityTargetWarningReason, QualityUnit, QualityWarning,
    QualityWarningReason,
};
