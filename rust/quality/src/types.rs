use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vesicle_agent_loop::provider::{ResponseUsage, ToolCall};
use vesicle_harness::QualityMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityError {
    pub code: &'static str,
    pub message: String,
}

impl QualityError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for QualityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for QualityError {}

impl From<vesicle_session::SessionError> for QualityError {
    fn from(error: vesicle_session::SessionError) -> Self {
        Self::new("quality.session_error", error.message)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum QualityCandidateType {
    #[serde(rename = "runtime.prose")]
    RuntimeProse,
    #[serde(rename = "stage.prose")]
    StageProse,
    #[serde(rename = "dyad.character-response")]
    DyadCharacterResponse,
    #[serde(rename = "scene.prose")]
    SceneProse,
    #[serde(rename = "orchestrator-authored-prose")]
    OrchestratorAuthoredProse,
    #[serde(rename = "audit.target-prose")]
    AuditTargetProse,
}

impl QualityCandidateType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeProse => "runtime.prose",
            Self::StageProse => "stage.prose",
            Self::DyadCharacterResponse => "dyad.character-response",
            Self::SceneProse => "scene.prose",
            Self::OrchestratorAuthoredProse => "orchestrator-authored-prose",
            Self::AuditTargetProse => "audit.target-prose",
        }
    }
}

/// UTF-16 code-unit half-open range `[start, end)` in the normalized candidate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct QualityProtectedRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum QualityMetricSignal {
    #[serde(rename = "em_dash_per_100_chars")]
    EmDashPer100Chars,
    #[serde(rename = "period_per_100_chars")]
    PeriodPer100Chars,
    #[serde(rename = "micro_action_per_1000_chars")]
    MicroActionPer1000Chars,
    #[serde(rename = "action_list_verbs_per_paragraph")]
    ActionListVerbsPerParagraph,
    #[serde(rename = "cliche_per_1000_chars")]
    ClichePer1000Chars,
    #[serde(rename = "metaphor_markers_per_1000_chars")]
    MetaphorMarkersPer1000Chars,
    #[serde(rename = "reasoning_chain_per_1000_chars")]
    ReasoningChainPer1000Chars,
    #[serde(rename = "abstract_summary_per_1000_chars")]
    AbstractSummaryPer1000Chars,
}

impl QualityMetricSignal {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EmDashPer100Chars => "em_dash_per_100_chars",
            Self::PeriodPer100Chars => "period_per_100_chars",
            Self::MicroActionPer1000Chars => "micro_action_per_1000_chars",
            Self::ActionListVerbsPerParagraph => "action_list_verbs_per_paragraph",
            Self::ClichePer1000Chars => "cliche_per_1000_chars",
            Self::MetaphorMarkersPer1000Chars => "metaphor_markers_per_1000_chars",
            Self::ReasoningChainPer1000Chars => "reasoning_chain_per_1000_chars",
            Self::AbstractSummaryPer1000Chars => "abstract_summary_per_1000_chars",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "em_dash_per_100_chars" => Some(Self::EmDashPer100Chars),
            "period_per_100_chars" => Some(Self::PeriodPer100Chars),
            "micro_action_per_1000_chars" => Some(Self::MicroActionPer1000Chars),
            "action_list_verbs_per_paragraph" => Some(Self::ActionListVerbsPerParagraph),
            "cliche_per_1000_chars" => Some(Self::ClichePer1000Chars),
            "metaphor_markers_per_1000_chars" => Some(Self::MetaphorMarkersPer1000Chars),
            "reasoning_chain_per_1000_chars" => Some(Self::ReasoningChainPer1000Chars),
            "abstract_summary_per_1000_chars" => Some(Self::AbstractSummaryPer1000Chars),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityMetricOperator {
    Gte,
    Gt,
    Lte,
    Lt,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct QualityMetricPattern {
    pub id: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityMetric {
    pub signal: QualityMetricSignal,
    pub operator: QualityMetricOperator,
    pub threshold: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_matches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_core_matches: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_buckets: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_separators: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_dialogue: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patterns: Option<Vec<QualityMetricPattern>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityUnit {
    Candidate,
    Paragraph,
    Sentence,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum QualityMatcher {
    Literal {
        value: String,
        unit: QualityUnit,
    },
    Regex {
        value: String,
        unit: QualityUnit,
        #[serde(skip_serializing_if = "Option::is_none")]
        flags: Option<String>,
    },
    Metric {
        unit: QualityUnit,
        metric: QualityMetric,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityMaturity {
    Experimental,
    Stable,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct QualityDetectorRule {
    pub id: String,
    pub tier: String,
    pub lang: String,
    pub title: String,
    pub severity: String,
    pub maturity: QualityMaturity,
    pub targets: Vec<String>,
    pub matcher: QualityMatcher,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityJudgeEvidence {
    pub mode: String,
    pub min_code_points: usize,
    pub max_code_points: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct QualityJudgeRule {
    pub id: String,
    pub title: String,
    pub severity: String,
    pub maturity: QualityMaturity,
    pub targets: Vec<String>,
    pub source: String,
    pub evidence: QualityJudgeEvidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct QualityJudgeContract {
    pub rubric: String,
    pub rules: Vec<QualityJudgeRule>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualitySemanticRewriteModelScope {
    pub protocol: String,
    pub model_family: String,
    pub model_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityCalibration {
    pub corpus_sha256: String,
    pub report_sha256: String,
    pub threshold_version: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyActivation {
    Inactive,
    Active,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualitySemanticRewritePolicy {
    pub schema: String,
    pub module: String,
    pub policy_version: String,
    pub activation: PolicyActivation,
    pub target_types: Vec<QualityCandidateType>,
    pub blocking_rule_ids: Vec<String>,
    pub minimum_confidence_by_rule: BTreeMap<String, f64>,
    pub model_scopes: Vec<QualitySemanticRewriteModelScope>,
    pub on_unknown_model: String,
    pub on_inconclusive: String,
    pub multi_target_action: String,
    pub calibration: QualityCalibration,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct QualityProjectionCounts {
    pub guidance: usize,
    pub detector: usize,
    pub judge: usize,
    pub replacement: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct QualityPreprocessing {
    pub line_endings: String,
    pub unicode_normalization: String,
    pub offset_basis: String,
    pub protected_regions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityRulePackManifest {
    pub schema: String,
    pub module: String,
    pub version: String,
    pub primary_language: String,
    pub source_repository: String,
    pub source_commit: String,
    pub source_state: String,
    pub source_hash: String,
    pub module_input_hash: String,
    pub compiler_hash: String,
    pub rule_count: usize,
    pub projection_counts: QualityProjectionCounts,
    pub required_capabilities: Vec<String>,
    pub preprocessing: QualityPreprocessing,
    pub artifacts: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct QualityRuntimeContext {
    pub pack_directory: String,
    pub pack_id: String,
    pub pack_version: String,
    pub source_commit: String,
    pub manifest_sha256: String,
    pub rule_manifest: QualityRulePackManifest,
    pub rules: Vec<QualityDetectorRule>,
    pub guidance: Option<String>,
    pub judge: Option<QualityJudgeContract>,
    pub semantic_rewrite_policy: Option<QualitySemanticRewritePolicy>,
    pub engine_modes: BTreeMap<String, QualityMode>,
    pub agent_modes: BTreeMap<String, QualityMode>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityCandidate {
    pub producer: String,
    pub candidate_type: QualityCandidateType,
    pub content: String,
    pub protected_ranges: Vec<QualityProtectedRange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityArtifactOperation {
    Create,
    Write,
    Replace,
    Append,
}

impl QualityArtifactOperation {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "create" => Some(Self::Create),
            "write" => Some(Self::Write),
            "replace" => Some(Self::Replace),
            "append" => Some(Self::Append),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualityArtifactTarget {
    pub id: String,
    pub kind: String,
    pub candidate_type: QualityCandidateType,
    pub path: String,
    pub operation: QualityArtifactOperation,
    pub mutation_call_ids: Vec<String>,
    pub post_image_hash: String,
    pub bytes: usize,
    pub rejected_hashes: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableQualityArtifactTarget {
    pub id: String,
    pub kind: String,
    pub candidate_type: QualityCandidateType,
    pub path: String,
    pub operation: QualityArtifactOperation,
    pub mutation_call_ids: Vec<String>,
    pub post_image_hash: String,
    pub bytes: usize,
    pub rejected_hashes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityFindingSource {
    Detector,
    Judge,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct QualityFindingMetric {
    pub signal: QualityMetricSignal,
    pub value: f64,
    pub threshold: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityFinding {
    pub rule_id: String,
    pub title: String,
    pub severity: String,
    pub maturity: QualityMaturity,
    pub start: usize,
    pub end: usize,
    pub evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<QualityFindingSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite_instruction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metric: Option<QualityFindingMetric>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityFindingSummary {
    pub rule_id: String,
    pub title: String,
    pub severity: String,
    pub maturity: QualityMaturity,
    pub evidence: String,
    pub source: QualityFindingSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityJudgeStatus {
    NotRun,
    Valid,
    Invalid,
    TimedOut,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperimentalQualityProfileSnapshot {
    pub mode: String,
    pub provider_id: String,
    pub model_id: String,
    pub protocol: String,
    pub judge_timeout_ms: u32,
    pub config_identity: String,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityAssessment {
    pub target_id: String,
    pub candidate_hash: String,
    pub detector_findings: Vec<QualityFinding>,
    pub judge_findings: Vec<QualityFinding>,
    pub judge_status: QualityJudgeStatus,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityOutcome {
    Clean,
    Findings,
    RewriteRequired,
    Exhausted,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityAction {
    Deliver,
    Observe,
    Rewrite,
    AskUser,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityDecision {
    Pass,
    Observe,
    Rewrite,
    Exhausted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityTargetStatus {
    Clean,
    Findings,
    RewriteRequired,
    Warning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityTargetKind {
    AssistantResponse,
    ArtifactPostImage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityTargetWarningReason {
    JudgeInvalid,
    JudgeTimeout,
    JudgeUnavailable,
    DetectorBudgetExhausted,
    TargetUnreadable,
    TargetOversize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityWarningReason {
    Exhausted,
    JudgeInvalid,
    JudgeTimeout,
    JudgeUnavailable,
    DetectorBudgetExhausted,
    TargetUnreadable,
    TargetOversize,
    UserAbandoned,
}

impl From<QualityTargetWarningReason> for QualityWarningReason {
    fn from(reason: QualityTargetWarningReason) -> Self {
        match reason {
            QualityTargetWarningReason::JudgeInvalid => Self::JudgeInvalid,
            QualityTargetWarningReason::JudgeTimeout => Self::JudgeTimeout,
            QualityTargetWarningReason::JudgeUnavailable => Self::JudgeUnavailable,
            QualityTargetWarningReason::DetectorBudgetExhausted => Self::DetectorBudgetExhausted,
            QualityTargetWarningReason::TargetUnreadable => Self::TargetUnreadable,
            QualityTargetWarningReason::TargetOversize => Self::TargetOversize,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityEventTarget {
    pub id: String,
    pub kind: QualityTargetKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub candidate_hash: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
    pub status: QualityTargetStatus,
    pub finding_ids: Vec<String>,
    pub findings: Vec<QualityFindingSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_reason: Option<QualityTargetWarningReason>,
}

#[derive(Clone, Debug)]
pub struct QualityArtifactReadResult {
    pub target: QualityArtifactTarget,
    pub content: Option<String>,
    pub warning_reason: Option<QualityTargetWarningReason>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityEvent {
    pub guard: String,
    pub pack_id: String,
    pub pack_version: String,
    pub manifest_sha256: String,
    pub rule_version: String,
    pub rule_source_hash: String,
    pub producer: String,
    pub candidate_type: QualityCandidateType,
    pub candidate_hash: String,
    pub mode: String,
    pub attempt: usize,
    pub outcome: QualityOutcome,
    pub action: QualityAction,
    pub policy_version: String,
    pub targets: Vec<QualityEventTarget>,
    pub decision: QualityDecision,
    pub finding_ids: Vec<String>,
    pub detector_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_status: Option<QualityJudgeStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_request_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub judge_usage: Option<ResponseUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental_judge: Option<ExperimentalQualityProfileSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DetectorStatus {
    Complete,
    BudgetExhausted,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityEvaluation {
    pub normalized_content: String,
    pub candidate_hash: String,
    pub findings: Vec<QualityFinding>,
    pub blocking_findings: Vec<QualityFinding>,
    pub detector_status: DetectorStatus,
    pub detector_ms: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityDecisionCandidate {
    pub response_id: String,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_blocks: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_state: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
}

#[derive(Clone, Debug, Default)]
pub struct QualityRewriteState {
    pub attempts: usize,
    pub rejected_hashes: BTreeSet<String>,
    pub candidate_parts: Vec<String>,
    pub targets: Vec<QualityArtifactTarget>,
    pub warning_id: Option<String>,
    pub warning_target_ids: Option<Vec<String>>,
    pub candidate: Option<QualityDecisionCandidate>,
    pub experimental_judge: Option<ExperimentalQualityProfileSnapshot>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableQualityState {
    pub producer: String,
    pub pack_id: String,
    pub pack_version: String,
    pub manifest_sha256: String,
    pub rule_version: String,
    pub rule_source_hash: String,
    pub attempts: usize,
    pub rejected_hashes: Vec<String>,
    pub candidate_parts: Vec<String>,
    pub targets: Vec<DurableQualityArtifactTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_target_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<QualityDecisionCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub experimental_judge: Option<ExperimentalQualityProfileSnapshot>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityWarning {
    pub id: String,
    pub guard: String,
    pub reason: QualityWarningReason,
    pub producer: String,
    pub attempt: usize,
    pub targets: Vec<QualityEventTarget>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityResolutionKind {
    RevisedClean,
    AcceptedByUser,
    StoppedByUser,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityResolution {
    pub warning_id: String,
    pub resolution: QualityResolutionKind,
    pub target_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityDecisionTargetRef {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub finding_ids: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityDecisionReason {
    Exhausted,
    Interrupted,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityDecisionRequest {
    pub id: String,
    pub reason: QualityDecisionReason,
    pub producer: String,
    pub finding_count: usize,
    pub targets: Vec<QualityDecisionTargetRef>,
    pub can_retry: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum QualityDecisionPhase {
    BeforeMutations,
    AfterMutations,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityDecisionPoint {
    pub request: QualityDecisionRequest,
    pub warning: QualityWarning,
    pub quality_state: DurableQualityState,
    pub candidate: QualityDecisionCandidate,
    pub phase: QualityDecisionPhase,
    pub candidate_recorded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QualityDecisionAction {
    Accept,
    Stop,
    Retry,
}

pub(crate) fn quality_mode_str(mode: QualityMode) -> &'static str {
    match mode {
        QualityMode::Off => "off",
        QualityMode::Observe => "observe",
        QualityMode::Rewrite => "rewrite",
        QualityMode::Strict => "strict",
        QualityMode::Analyze => "analyze",
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(crate) fn bounded_usage(usage: &ResponseUsage) -> ResponseUsage {
    let finite = |value: Option<f64>| value.filter(|v| v.is_finite());
    ResponseUsage {
        context_input_tokens: finite(usage.context_input_tokens),
        input_tokens: finite(usage.input_tokens),
        output_tokens: finite(usage.output_tokens),
        total_tokens: finite(usage.total_tokens),
        cache_read_input_tokens: finite(usage.cache_read_input_tokens),
        cache_write_input_tokens: finite(usage.cache_write_input_tokens),
        cache_hit_input_tokens: finite(usage.cache_hit_input_tokens),
        cache_miss_input_tokens: finite(usage.cache_miss_input_tokens),
        reasoning_tokens: finite(usage.reasoning_tokens),
        effective_tokens: finite(usage.effective_tokens),
        provider_details: None,
    }
}
