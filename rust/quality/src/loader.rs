use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use regress::{Flags, Regex};
use serde_json::{Map, Value};
use vesicle_harness::{QualityMode, VerifiedPack};

use crate::{
    metrics::is_document_metric_signal,
    types::{
        PolicyActivation, QualityCalibration, QualityCandidateType, QualityDetectorRule,
        QualityError, QualityJudgeContract, QualityJudgeEvidence, QualityJudgeRule, QualityMatcher,
        QualityMaturity, QualityMetric, QualityMetricOperator, QualityMetricPattern,
        QualityMetricSignal, QualityPreprocessing, QualityProjectionCounts,
        QualityRulePackManifest, QualityRuntimeContext, QualitySemanticRewriteModelScope,
        QualitySemanticRewritePolicy, QualityUnit, is_sha256_hex, sha256_hex,
    },
};

const DOCUMENT_METRICS_CAPABILITY: &str = "quality-detector/document-metrics@1";
const SEMANTIC_JUDGE_CAPABILITY: &str = "quality-judge/anti-ai-flavor@1";
const SEMANTIC_REWRITE_POLICY_CAPABILITY: &str = "quality-policy/semantic-rewrite@1";
const MAX_METRIC_PATTERNS: usize = 64;
const MAX_METRIC_PATTERN_LEN: usize = 2_048;
const MAX_METRIC_PATTERN_QUANTIFIERS: usize = 25;
const MAX_METRIC_PATTERN_REPETITION: usize = 64;
const MAX_METRIC_PATTERN_COMBINATIONS: usize = 4_096;
const MAX_METRIC_PATTERN_BRANCHES: usize = 64;

const REQUIRED_PROTECTED_REGIONS: [&str; 5] = [
    "markdown-fenced-code",
    "markdown-blockquote",
    "html-comment",
    "prism-hud",
    "host-provided-ranges",
];

type JsonObject = Map<String, Value>;

/// Load and validate the anti-ai-flavor quality runtime directly from a verified
/// Harness Pack's in-memory byte-verified inventory.
pub fn load_quality_runtime_from_pack(
    pack: &VerifiedPack,
    pack_directory: &Path,
) -> Result<QualityRuntimeContext, QualityError> {
    let inventory = pack.inventory();
    let harness_manifest = inventory.manifest();
    let module = harness_manifest
        .rule_modules
        .iter()
        .find(|entry| entry.id == "anti-ai-flavor")
        .ok_or_else(|| {
            QualityError::new(
                "quality.missing_rule_module",
                "Harness Pack does not declare the anti-ai-flavor Rule Pack.",
            )
        })?;
    let (module_prefix, _) = module.manifest.rsplit_once('/').ok_or_else(|| {
        QualityError::new(
            "quality.invalid_module_path",
            format!("Unsafe Harness Pack path: {}.", module.manifest),
        )
    })?;
    let manifest_bytes = inventory.asset(&module.manifest).ok_or_else(|| {
        QualityError::new(
            "quality.missing_manifest",
            format!(
                "Cannot load anti-ai-flavor Rule Pack manifest {}.",
                module.manifest
            ),
        )
    })?;
    let manifest_value: Value = serde_json::from_slice(manifest_bytes).map_err(|error| {
        QualityError::new(
            "quality.invalid_manifest",
            format!("Cannot parse anti-ai-flavor Rule Pack manifest: {error}"),
        )
    })?;
    let rule_manifest = parse_rule_pack_manifest(&manifest_value)?;
    let reader = |rel: &str| -> Result<Vec<u8>, QualityError> {
        let logical = format!("{module_prefix}/{rel}");
        inventory.asset(&logical).map(Vec::from).ok_or_else(|| {
            QualityError::new(
                "quality.missing_artifact",
                format!("Cannot load Rule Pack artifact {rel}."),
            )
        })
    };
    let loaded = load_verified_artifacts(&rule_manifest, &reader)?;

    let engine_modes = harness_manifest
        .quality_bindings
        .iter()
        .map(|(owner, bindings)| {
            (
                owner.clone(),
                bindings
                    .get("anti-ai-flavor")
                    .copied()
                    .unwrap_or(QualityMode::Off),
            )
        })
        .collect();
    let agent_modes = harness_manifest
        .agent_quality_bindings
        .iter()
        .map(|(owner, bindings)| {
            (
                owner.clone(),
                bindings
                    .get("anti-ai-flavor")
                    .copied()
                    .unwrap_or(QualityMode::Off),
            )
        })
        .collect();

    Ok(QualityRuntimeContext {
        pack_directory: pack_directory.display().to_string(),
        pack_id: harness_manifest.id.clone(),
        pack_version: harness_manifest.version.clone(),
        source_commit: harness_manifest.source_commit.clone(),
        manifest_sha256: inventory.manifest_sha256().to_owned(),
        rule_manifest,
        rules: loaded.rules,
        guidance: loaded.guidance,
        judge: loaded.judge,
        semantic_rewrite_policy: loaded.semantic_rewrite_policy,
        engine_modes,
        agent_modes,
    })
}

/// Load and validate a standalone Rule Pack directory (e.g., `assets/quality/anti-ai-flavor`)
/// with caller-supplied Harness metadata. Verifies every artifact's SHA-256 and schemas.
pub fn load_quality_runtime_from_module_dir(
    module_directory: &Path,
    pack_id: &str,
    pack_version: &str,
    source_commit: &str,
    manifest_sha256: &str,
    engine_modes: BTreeMap<String, QualityMode>,
    agent_modes: BTreeMap<String, QualityMode>,
) -> Result<QualityRuntimeContext, QualityError> {
    let manifest_path = resolve_contained(module_directory, "manifest.json", "Rule Pack")?;
    let manifest_bytes = fs::read(&manifest_path).map_err(|error| {
        QualityError::new(
            "quality.missing_manifest",
            format!("Cannot load anti-ai-flavor Rule Pack manifest: {error}"),
        )
    })?;
    let manifest_value: Value = serde_json::from_slice(&manifest_bytes).map_err(|error| {
        QualityError::new(
            "quality.invalid_manifest",
            format!("Cannot parse anti-ai-flavor Rule Pack manifest: {error}"),
        )
    })?;
    let rule_manifest = parse_rule_pack_manifest(&manifest_value)?;
    let reader = |rel: &str| -> Result<Vec<u8>, QualityError> {
        let path = resolve_contained(module_directory, rel, "Rule Pack")?;
        fs::read(&path).map_err(|error| {
            QualityError::new(
                "quality.missing_artifact",
                format!("Cannot load Rule Pack artifact {rel}: {error}"),
            )
        })
    };
    let loaded = load_verified_artifacts(&rule_manifest, &reader)?;

    Ok(QualityRuntimeContext {
        pack_directory: module_directory.display().to_string(),
        pack_id: pack_id.to_owned(),
        pack_version: pack_version.to_owned(),
        source_commit: source_commit.to_owned(),
        manifest_sha256: manifest_sha256.to_owned(),
        rule_manifest,
        rules: loaded.rules,
        guidance: loaded.guidance,
        judge: loaded.judge,
        semantic_rewrite_policy: loaded.semantic_rewrite_policy,
        engine_modes,
        agent_modes,
    })
}

struct VerifiedArtifacts {
    rules: Vec<QualityDetectorRule>,
    guidance: Option<String>,
    judge: Option<QualityJudgeContract>,
    semantic_rewrite_policy: Option<QualitySemanticRewritePolicy>,
}

fn load_verified_artifacts<F>(
    manifest: &QualityRulePackManifest,
    read_artifact: &F,
) -> Result<VerifiedArtifacts, QualityError>
where
    F: Fn(&str) -> Result<Vec<u8>, QualityError>,
{
    let mut cached = BTreeMap::<String, Vec<u8>>::new();
    for (path, expected_hash) in &manifest.artifacts {
        let bytes = read_artifact(path)?;
        let actual_hash = sha256_hex(&bytes);
        if &actual_hash != expected_hash {
            return Err(QualityError::new(
                "quality.artifact_hash_mismatch",
                format!("Rule Pack artifact hash mismatch: {path}."),
            ));
        }
        cached.insert(path.clone(), bytes);
    }

    validate_published_schemas(manifest, &cached)?;

    let mut rules = Vec::new();
    for (path, bytes) in &cached {
        if is_projection_path(path, "detector-rules.") {
            let value: Value = serde_json::from_slice(bytes).map_err(|error| {
                QualityError::new(
                    "quality.invalid_detector_rules",
                    format!("Cannot parse Detector rules {path}: {error}"),
                )
            })?;
            rules.extend(parse_detector_rules(&value, &manifest.module)?);
        }
    }

    if rules.len() != manifest.projection_counts.detector {
        return Err(QualityError::new(
            "quality.detector_count_mismatch",
            format!(
                "Rule Pack detector count mismatch: manifest={}, loaded={}.",
                manifest.projection_counts.detector,
                rules.len()
            ),
        ));
    }
    let unique_ids: BTreeSet<&str> = rules.iter().map(|rule| rule.id.as_str()).collect();
    if unique_ids.len() != rules.len() {
        return Err(QualityError::new(
            "quality.duplicate_rule_id",
            "Rule Pack detector rule ids must be unique across languages.",
        ));
    }

    let document_metric_pattern_count: usize = rules
        .iter()
        .map(|rule| match &rule.matcher {
            QualityMatcher::Metric { metric, .. } if is_document_metric_signal(metric.signal) => {
                metric.patterns.as_ref().map_or(0, Vec::len)
            }
            _ => 0,
        })
        .sum();
    if document_metric_pattern_count > MAX_METRIC_PATTERNS {
        return Err(QualityError::new(
            "quality.too_many_metric_patterns",
            format!(
                "Rule Pack document metrics must not contain more than {MAX_METRIC_PATTERNS} patterns in total."
            ),
        ));
    }
    let uses_document_metrics = rules.iter().any(|rule| {
        matches!(
            &rule.matcher,
            QualityMatcher::Metric { metric, .. } if is_document_metric_signal(metric.signal)
        )
    });
    if uses_document_metrics
        && !manifest
            .required_capabilities
            .iter()
            .any(|cap| cap == DOCUMENT_METRICS_CAPABILITY)
    {
        return Err(QualityError::new(
            "quality.missing_capability",
            format!("Rule Pack document metrics require {DOCUMENT_METRICS_CAPABILITY}."),
        ));
    }

    let guidance_path = format!("guidance.{}.md", manifest.primary_language);
    let guidance = cached
        .get(&guidance_path)
        .map(|bytes| {
            std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| {
                QualityError::new(
                    "quality.invalid_guidance",
                    format!("Guidance file {guidance_path} must be UTF-8."),
                )
            })
        })
        .transpose()?;

    let judge = if manifest
        .required_capabilities
        .iter()
        .any(|cap| cap == SEMANTIC_JUDGE_CAPABILITY)
    {
        Some(load_judge_contract(manifest, &cached)?)
    } else {
        None
    };

    let semantic_rewrite_policy = if manifest
        .required_capabilities
        .iter()
        .any(|cap| cap == SEMANTIC_REWRITE_POLICY_CAPABILITY)
    {
        Some(load_semantic_rewrite_policy(&cached, judge.as_ref())?)
    } else {
        None
    };

    Ok(VerifiedArtifacts {
        rules,
        guidance,
        judge,
        semantic_rewrite_policy,
    })
}

fn load_judge_contract(
    manifest: &QualityRulePackManifest,
    cached: &BTreeMap<String, Vec<u8>>,
) -> Result<QualityJudgeContract, QualityError> {
    let rubric_path = format!("judge-rubric.{}.md", manifest.primary_language);
    let rubric_bytes = cached.get(&rubric_path).ok_or_else(|| {
        QualityError::new(
            "quality.missing_judge_rubric",
            format!("Rule Pack is missing Semantic Judge rubric {rubric_path}."),
        )
    })?;
    let rubric = std::str::from_utf8(rubric_bytes)
        .map_err(|_| {
            QualityError::new(
                "quality.invalid_judge_rubric",
                format!("Semantic Judge rubric {rubric_path} must be UTF-8."),
            )
        })?
        .to_owned();
    if rubric.trim().is_empty() {
        return Err(QualityError::new(
            "quality.empty_judge_rubric",
            format!("Semantic Judge rubric {rubric_path} must not be empty."),
        ));
    }
    let mut rules = Vec::new();
    let mut found_rule_file = false;
    for (path, bytes) in cached {
        if is_projection_path(path, "judge-rules.") {
            found_rule_file = true;
            let value: Value = serde_json::from_slice(bytes).map_err(|error| {
                QualityError::new(
                    "quality.invalid_judge_rules",
                    format!("Cannot parse Semantic Judge rules {path}: {error}"),
                )
            })?;
            rules.extend(parse_judge_rules(&value, &manifest.module)?);
        }
    }
    if !found_rule_file {
        return Err(QualityError::new(
            "quality.missing_judge_rules",
            "Rule Pack does not publish Semantic Judge rules.",
        ));
    }
    if rules.len() != manifest.projection_counts.judge {
        return Err(QualityError::new(
            "quality.judge_count_mismatch",
            format!(
                "Rule Pack Judge count mismatch: manifest={}, loaded={}.",
                manifest.projection_counts.judge,
                rules.len()
            ),
        ));
    }
    let unique_ids: BTreeSet<&str> = rules.iter().map(|rule| rule.id.as_str()).collect();
    if unique_ids.len() != rules.len() {
        return Err(QualityError::new(
            "quality.duplicate_judge_rule_id",
            "Rule Pack Semantic Judge rule ids must be unique across languages.",
        ));
    }
    Ok(QualityJudgeContract { rubric, rules })
}

fn load_semantic_rewrite_policy(
    cached: &BTreeMap<String, Vec<u8>>,
    judge: Option<&QualityJudgeContract>,
) -> Result<QualitySemanticRewritePolicy, QualityError> {
    let Some(judge) = judge else {
        return Err(QualityError::new(
            "quality.missing_capability",
            format!("Semantic Rewrite Policy requires {SEMANTIC_JUDGE_CAPABILITY}."),
        ));
    };
    let path = "data/semantic-rewrite-policy.json";
    let bytes = cached.get(path).ok_or_else(|| {
        QualityError::new(
            "quality.missing_rewrite_policy",
            format!("Rule Pack is missing Semantic Rewrite Policy {path}."),
        )
    })?;
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        QualityError::new(
            "quality.invalid_rewrite_policy",
            format!("Cannot parse Semantic Rewrite Policy {path}: {error}"),
        )
    })?;
    let policy = parse_semantic_rewrite_policy(&value, &judge.rules)?;
    if policy.activation != PolicyActivation::Active {
        return Err(QualityError::new(
            "quality.inactive_rewrite_policy",
            "Semantic Rewrite Policy must be active when its capability is required.",
        ));
    }
    if is_zero_hash(&policy.calibration.corpus_sha256)
        || is_zero_hash(&policy.calibration.report_sha256)
    {
        return Err(QualityError::new(
            "quality.invalid_calibration_hash",
            "Semantic Rewrite Policy calibration digests must not be zero hashes.",
        ));
    }
    Ok(policy)
}

pub fn parse_rule_pack_manifest(value: &Value) -> Result<QualityRulePackManifest, QualityError> {
    let raw = strict_object(
        value,
        "Rule Pack manifest",
        &[
            "schema",
            "module",
            "version",
            "primaryLanguage",
            "sourceRepository",
            "sourceCommit",
            "sourceState",
            "sourceHash",
            "moduleInputHash",
            "compilerHash",
            "ruleCount",
            "projectionCounts",
            "requiredCapabilities",
            "preprocessing",
            "sources",
            "corpora",
            "artifacts",
        ],
    )?;
    if raw["schema"] != "rule-pack/v1" {
        return Err(QualityError::new(
            "quality.unsupported_schema",
            "Unsupported Rule Pack schema.",
        ));
    }
    if raw["module"] != "anti-ai-flavor" {
        return Err(QualityError::new(
            "quality.invalid_module",
            "Rule Pack module must be anti-ai-flavor.",
        ));
    }
    let version = nonempty_string(&raw["version"], "Rule Pack version")?;
    if !is_semver(&version) {
        return Err(QualityError::new(
            "quality.invalid_version",
            "Rule Pack version must be SemVer.",
        ));
    }
    let source_state = nonempty_string(&raw["sourceState"], "Rule Pack sourceState")?;
    if source_state != "clean" && source_state != "dirty" {
        return Err(QualityError::new(
            "quality.invalid_source_state",
            "Rule Pack sourceState is invalid.",
        ));
    }
    if source_state != "clean" {
        return Err(QualityError::new(
            "quality.dirty_source_state",
            "Rule Pack sourceState must be clean.",
        ));
    }
    let counts_raw = strict_object(
        &raw["projectionCounts"],
        "Rule Pack projectionCounts",
        &["guidance", "detector", "judge", "replacement"],
    )?;
    let prep_raw = strict_object(
        &raw["preprocessing"],
        "Rule Pack preprocessing",
        &[
            "line_endings",
            "unicode_normalization",
            "offset_basis",
            "protected_regions",
        ],
    )?;
    if prep_raw["line_endings"] != "LF"
        || prep_raw["unicode_normalization"] != "NFC"
        || prep_raw["offset_basis"] != "normalized-candidate"
    {
        return Err(QualityError::new(
            "quality.unsupported_preprocessing",
            "Rule Pack preprocessing contract is unsupported.",
        ));
    }
    let protected_regions = string_list(
        &prep_raw["protected_regions"],
        "Rule Pack protected_regions",
    )?;
    let expected_regions: BTreeSet<&str> = REQUIRED_PROTECTED_REGIONS.into_iter().collect();
    let actual_regions: BTreeSet<&str> = protected_regions.iter().map(String::as_str).collect();
    if actual_regions != expected_regions {
        return Err(QualityError::new(
            "quality.unsupported_protected_regions",
            "Rule Pack protected_regions contract is unsupported.",
        ));
    }
    let required_capabilities = string_list(
        &raw["requiredCapabilities"],
        "Rule Pack requiredCapabilities",
    )?;
    if !required_capabilities
        .iter()
        .any(|cap| cap == "quality-guard/anti-ai-flavor@1")
    {
        return Err(QualityError::new(
            "quality.missing_capability",
            "Rule Pack does not require quality-guard/anti-ai-flavor@1.",
        ));
    }

    let artifacts_raw = object_value(&raw["artifacts"], "Rule Pack artifacts")?;
    let mut artifacts = BTreeMap::new();
    for (path, hash) in artifacts_raw {
        if !is_safe_artifact_path(path) {
            return Err(QualityError::new(
                "quality.unsafe_artifact_path",
                format!("Unsafe Rule Pack artifact path: {path}."),
            ));
        }
        let hash_str = hash_value(hash, &format!("Rule Pack artifact hash {path}"))?;
        artifacts.insert(path.clone(), hash_str);
    }

    let sources = raw["sources"].as_array().ok_or_else(|| {
        QualityError::new(
            "quality.invalid_sources",
            "Rule Pack sources must be a list.",
        )
    })?;
    let mut source_ids = BTreeSet::new();
    for (index, item) in sources.iter().enumerate() {
        let label = format!("Rule Pack source {}", index + 1);
        let source = object_value(item, &label)?;
        let id = nonempty_string(
            source.get("id").unwrap_or(&Value::Null),
            &format!("{label} id"),
        )?;
        nonempty_string(
            source.get("status").unwrap_or(&Value::Null),
            &format!("{label} status"),
        )?;
        if !source_ids.insert(id) {
            return Err(QualityError::new(
                "quality.duplicate_source_id",
                "Rule Pack source ids must be unique.",
            ));
        }
    }

    let corpora = object_value(&raw["corpora"], "Rule Pack corpora")?;
    for (name, item) in corpora {
        let label = format!("Rule Pack corpus {name}");
        let corpus = strict_object(item, &label, &["cases", "hash"])?;
        positive_integer(&corpus["cases"], &format!("{label} cases"))?;
        let hash = hash_value(&corpus["hash"], &format!("{label} hash"))?;
        let artifact = format!("calibration/{name}.jsonl");
        if artifacts.get(&artifact) != Some(&hash) {
            return Err(QualityError::new(
                "quality.corpus_hash_mismatch",
                format!("Rule Pack corpus {name} hash does not match {artifact}."),
            ));
        }
    }

    Ok(QualityRulePackManifest {
        schema: "rule-pack/v1".into(),
        module: "anti-ai-flavor".into(),
        version,
        primary_language: nonempty_string(&raw["primaryLanguage"], "Rule Pack primaryLanguage")?,
        source_repository: nonempty_string(&raw["sourceRepository"], "Rule Pack sourceRepository")?,
        source_commit: nonempty_string(&raw["sourceCommit"], "Rule Pack sourceCommit")?,
        source_state,
        source_hash: hash_value(&raw["sourceHash"], "Rule Pack sourceHash")?,
        module_input_hash: hash_value(&raw["moduleInputHash"], "Rule Pack moduleInputHash")?,
        compiler_hash: hash_value(&raw["compilerHash"], "Rule Pack compilerHash")?,
        rule_count: positive_integer(&raw["ruleCount"], "Rule Pack ruleCount")?,
        projection_counts: QualityProjectionCounts {
            guidance: non_negative_integer(&counts_raw["guidance"], "Rule Pack guidance count")?,
            detector: non_negative_integer(&counts_raw["detector"], "Rule Pack detector count")?,
            judge: non_negative_integer(&counts_raw["judge"], "Rule Pack judge count")?,
            replacement: non_negative_integer(
                &counts_raw["replacement"],
                "Rule Pack replacement count",
            )?,
        },
        required_capabilities,
        preprocessing: QualityPreprocessing {
            line_endings: "LF".into(),
            unicode_normalization: "NFC".into(),
            offset_basis: "normalized-candidate".into(),
            protected_regions,
        },
        artifacts,
    })
}

pub fn parse_detector_rules(
    value: &Value,
    expected_module: &str,
) -> Result<Vec<QualityDetectorRule>, QualityError> {
    let raw = strict_object(
        value,
        "Detector rules",
        &["schema", "module", "language", "rules"],
    )?;
    if raw["schema"] != "detector-rules/v1" {
        return Err(QualityError::new(
            "quality.unsupported_schema",
            "Unsupported Detector rules schema.",
        ));
    }
    if raw["module"].as_str() != Some(expected_module) {
        return Err(QualityError::new(
            "quality.module_mismatch",
            "Detector rules module does not match the Rule Pack.",
        ));
    }
    let language = nonempty_string(&raw["language"], "Detector rules language")?;
    let items = raw["rules"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_detector_rules",
                "Detector rules must be a non-empty list.",
            )
        })?;
    items
        .iter()
        .enumerate()
        .map(|(index, item)| parse_detector_rule(item, &language, index))
        .collect()
}

pub fn parse_judge_rules(
    value: &Value,
    expected_module: &str,
) -> Result<Vec<QualityJudgeRule>, QualityError> {
    let raw = strict_object(
        value,
        "Semantic Judge rules",
        &["schema", "module", "language", "rules"],
    )?;
    if raw["schema"] != "judge-rules/v1" {
        return Err(QualityError::new(
            "quality.unsupported_schema",
            "Unsupported Semantic Judge rules schema.",
        ));
    }
    if raw["module"].as_str() != Some(expected_module) {
        return Err(QualityError::new(
            "quality.module_mismatch",
            "Semantic Judge rules module does not match the Rule Pack.",
        ));
    }
    nonempty_string(&raw["language"], "Semantic Judge rules language")?;
    let items = raw["rules"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_judge_rules",
                "Semantic Judge rules must be a non-empty list.",
            )
        })?;
    let mut rules = Vec::with_capacity(items.len());
    let mut ids = BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let label = format!("Semantic Judge rule {}", index + 1);
        let rule = strict_object(
            item,
            &label,
            &[
                "id", "title", "severity", "maturity", "targets", "source", "evidence",
            ],
        )?;
        let id = nonempty_string(&rule["id"], &format!("{label} id"))?;
        if !is_kebab_case(&id) {
            return Err(QualityError::new(
                "quality.invalid_judge_rule",
                format!("{label} id must be kebab-case."),
            ));
        }
        let maturity = parse_maturity(&rule["maturity"], &format!("{label} maturity"))?;
        let evidence = strict_object(
            &rule["evidence"],
            &format!("{label} evidence"),
            &["mode", "minCodePoints", "maxCodePoints"],
        )?;
        if evidence["mode"] != "exact-substring" {
            return Err(QualityError::new(
                "quality.unsupported_evidence_mode",
                format!("{label} evidence mode is unsupported."),
            ));
        }
        let min_code_points = positive_integer(
            &evidence["minCodePoints"],
            &format!("{label} evidence minCodePoints"),
        )?;
        let max_code_points = positive_integer(
            &evidence["maxCodePoints"],
            &format!("{label} evidence maxCodePoints"),
        )?;
        if max_code_points > 512 || min_code_points > max_code_points {
            return Err(QualityError::new(
                "quality.invalid_evidence_bounds",
                format!("{label} evidence bounds are invalid."),
            ));
        }
        if !ids.insert(id.clone()) {
            return Err(QualityError::new(
                "quality.duplicate_judge_rule_id",
                "Semantic Judge rule ids must be unique.",
            ));
        }
        rules.push(QualityJudgeRule {
            id,
            title: nonempty_string(&rule["title"], &format!("{label} title"))?,
            severity: nonempty_string(&rule["severity"], &format!("{label} severity"))?,
            maturity,
            targets: string_list(&rule["targets"], &format!("{label} targets"))?,
            source: nonempty_string(&rule["source"], &format!("{label} source"))?,
            evidence: QualityJudgeEvidence {
                mode: "exact-substring".into(),
                min_code_points,
                max_code_points,
            },
        });
    }
    Ok(rules)
}

pub fn parse_semantic_rewrite_policy(
    value: &Value,
    judge_rules: &[QualityJudgeRule],
) -> Result<QualitySemanticRewritePolicy, QualityError> {
    let raw = strict_object(
        value,
        "Semantic Rewrite Policy",
        &[
            "schema",
            "module",
            "policyVersion",
            "activation",
            "targetTypes",
            "blockingRuleIds",
            "minimumConfidenceByRule",
            "modelScopes",
            "onUnknownModel",
            "onInconclusive",
            "multiTargetAction",
            "calibration",
        ],
    )?;
    if raw["schema"] != "quality-semantic-rewrite-policy/v1" {
        return Err(QualityError::new(
            "quality.unsupported_schema",
            "Unsupported Semantic Rewrite Policy schema.",
        ));
    }
    if raw["module"] != "anti-ai-flavor" {
        return Err(QualityError::new(
            "quality.invalid_module",
            "Semantic Rewrite Policy module must be anti-ai-flavor.",
        ));
    }
    if raw["policyVersion"] != "quality-policy/v2" {
        return Err(QualityError::new(
            "quality.unsupported_policy_version",
            "Semantic Rewrite Policy version is unsupported.",
        ));
    }
    let activation =
        match nonempty_string(&raw["activation"], "Semantic Rewrite Policy activation")?.as_str() {
            "inactive" => PolicyActivation::Inactive,
            "active" => PolicyActivation::Active,
            _ => {
                return Err(QualityError::new(
                    "quality.invalid_policy",
                    "Semantic Rewrite Policy activation is invalid.",
                ));
            }
        };
    let target_types_raw = string_list(&raw["targetTypes"], "Semantic Rewrite Policy targetTypes")?;
    if target_types_raw.is_empty() || target_types_raw.iter().any(|t| t != "runtime.prose") {
        return Err(QualityError::new(
            "quality.invalid_policy",
            "Semantic Rewrite Policy targetTypes are unsupported.",
        ));
    }
    let blocking_rule_ids = string_list(
        &raw["blockingRuleIds"],
        "Semantic Rewrite Policy blockingRuleIds",
    )?;
    if blocking_rule_ids.is_empty() {
        return Err(QualityError::new(
            "quality.invalid_policy",
            "Semantic Rewrite Policy must include blocking rules.",
        ));
    }
    let known: BTreeMap<&str, &QualityJudgeRule> = judge_rules
        .iter()
        .map(|rule| (rule.id.as_str(), rule))
        .collect();
    for rule_id in &blocking_rule_ids {
        let Some(rule) = known.get(rule_id.as_str()) else {
            return Err(QualityError::new(
                "quality.invalid_policy",
                format!("Semantic Rewrite Policy blocking rule is unsupported: {rule_id}."),
            ));
        };
        if rule.maturity != QualityMaturity::Stable
            || !rule.targets.iter().any(|t| t == "narrative-prose")
        {
            return Err(QualityError::new(
                "quality.invalid_policy",
                format!("Semantic Rewrite Policy blocking rule is unsupported: {rule_id}."),
            ));
        }
    }
    let min_conf_raw = object_value(
        &raw["minimumConfidenceByRule"],
        "Semantic Rewrite Policy minimumConfidenceByRule",
    )?;
    let blocking_set: BTreeSet<&str> = blocking_rule_ids.iter().map(String::as_str).collect();
    let conf_set: BTreeSet<&str> = min_conf_raw.keys().map(String::as_str).collect();
    if blocking_set != conf_set {
        return Err(QualityError::new(
            "quality.invalid_policy",
            "Semantic Rewrite Policy confidence rules must exactly match blocking rules.",
        ));
    }
    let mut minimum_confidence_by_rule = BTreeMap::new();
    for rule_id in &blocking_rule_ids {
        let Some(confidence) = min_conf_raw[rule_id]
            .as_f64()
            .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
        else {
            return Err(QualityError::new(
                "quality.invalid_policy",
                format!("Semantic Rewrite Policy confidence is invalid for {rule_id}."),
            ));
        };
        minimum_confidence_by_rule.insert(rule_id.clone(), confidence);
    }

    let scopes_raw = raw["modelScopes"]
        .as_array()
        .filter(|arr| !arr.is_empty())
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_policy",
                "Semantic Rewrite Policy modelScopes must be a non-empty list.",
            )
        })?;
    let mut model_scopes = Vec::with_capacity(scopes_raw.len());
    let mut scoped_models = BTreeSet::new();
    for (index, item) in scopes_raw.iter().enumerate() {
        let scope = parse_model_scope(item, index)?;
        for model_id in &scope.model_ids {
            if !scoped_models.insert(format!("{}\0{model_id}", scope.protocol)) {
                return Err(QualityError::new(
                    "quality.invalid_policy",
                    "Semantic Rewrite Policy model scopes must not overlap.",
                ));
            }
        }
        model_scopes.push(scope);
    }
    if raw["onUnknownModel"] != "observe" {
        return Err(QualityError::new(
            "quality.invalid_policy",
            "Semantic Rewrite Policy onUnknownModel must be observe.",
        ));
    }
    if raw["onInconclusive"] != "observe" {
        return Err(QualityError::new(
            "quality.invalid_policy",
            "Semantic Rewrite Policy onInconclusive must be observe.",
        ));
    }
    let multi_target_action = nonempty_string(
        &raw["multiTargetAction"],
        "Semantic Rewrite Policy multiTargetAction",
    )?;
    if multi_target_action != "inconclusive" && multi_target_action != "rewrite-with-warning" {
        return Err(QualityError::new(
            "quality.invalid_policy",
            "Semantic Rewrite Policy multiTargetAction is invalid.",
        ));
    }
    let cal_raw = strict_object(
        &raw["calibration"],
        "Semantic Rewrite Policy calibration",
        &["corpusSha256", "reportSha256", "thresholdVersion"],
    )?;
    Ok(QualitySemanticRewritePolicy {
        schema: "quality-semantic-rewrite-policy/v1".into(),
        module: "anti-ai-flavor".into(),
        policy_version: "quality-policy/v2".into(),
        activation,
        target_types: vec![QualityCandidateType::RuntimeProse],
        blocking_rule_ids,
        minimum_confidence_by_rule,
        model_scopes,
        on_unknown_model: "observe".into(),
        on_inconclusive: "observe".into(),
        multi_target_action,
        calibration: QualityCalibration {
            corpus_sha256: hash_value(
                &cal_raw["corpusSha256"],
                "Semantic Rewrite Policy corpusSha256",
            )?,
            report_sha256: hash_value(
                &cal_raw["reportSha256"],
                "Semantic Rewrite Policy reportSha256",
            )?,
            threshold_version: nonempty_string(
                &cal_raw["thresholdVersion"],
                "Semantic Rewrite Policy thresholdVersion",
            )?,
        },
    })
}

fn parse_model_scope(
    value: &Value,
    index: usize,
) -> Result<QualitySemanticRewriteModelScope, QualityError> {
    let label = format!("Semantic Rewrite Policy model scope {}", index + 1);
    let raw = strict_object(value, &label, &["protocol", "modelFamily", "modelIds"])?;
    let protocol = nonempty_string(&raw["protocol"], &format!("{label} protocol"))?;
    if !matches!(
        protocol.as_str(),
        "openai-chat-compatible" | "anthropic-messages" | "gemini-generate-content"
    ) {
        return Err(QualityError::new(
            "quality.invalid_policy",
            format!("{label} protocol is unsupported."),
        ));
    }
    let model_ids = string_list(&raw["modelIds"], &format!("{label} modelIds"))?;
    if model_ids.is_empty() {
        return Err(QualityError::new(
            "quality.invalid_policy",
            format!("{label} must include modelIds."),
        ));
    }
    Ok(QualitySemanticRewriteModelScope {
        protocol,
        model_family: nonempty_string(&raw["modelFamily"], &format!("{label} modelFamily"))?,
        model_ids,
    })
}

fn parse_detector_rule(
    value: &Value,
    language: &str,
    index: usize,
) -> Result<QualityDetectorRule, QualityError> {
    let label = format!("Detector rule {}", index + 1);
    let raw = strict_object(
        value,
        &label,
        &[
            "id", "tier", "lang", "title", "severity", "maturity", "targets", "matcher", "source",
        ],
    )?;
    let lang = nonempty_string(&raw["lang"], &format!("{label} lang"))?;
    if lang != language {
        return Err(QualityError::new(
            "quality.invalid_detector_rule",
            format!("{label} language does not match its file."),
        ));
    }
    let maturity = parse_maturity(&raw["maturity"], &format!("{label} maturity"))?;
    Ok(QualityDetectorRule {
        id: nonempty_string(&raw["id"], &format!("{label} id"))?,
        tier: nonempty_string(&raw["tier"], &format!("{label} tier"))?,
        lang,
        title: nonempty_string(&raw["title"], &format!("{label} title"))?,
        severity: nonempty_string(&raw["severity"], &format!("{label} severity"))?,
        maturity,
        targets: string_list(&raw["targets"], &format!("{label} targets"))?,
        matcher: parse_matcher(&raw["matcher"], index)?,
        source: nonempty_string(&raw["source"], &format!("{label} source"))?,
    })
}

fn parse_matcher(value: &Value, index: usize) -> Result<QualityMatcher, QualityError> {
    let label = format!("Detector rule {} matcher", index + 1);
    let raw = object_value(value, &label)?;
    let kind = nonempty_string(
        raw.get("kind").unwrap_or(&Value::Null),
        &format!("{label} kind"),
    )?;
    let unit = match nonempty_string(
        raw.get("unit").unwrap_or(&Value::Null),
        &format!("{label} unit"),
    )?
    .as_str()
    {
        "candidate" => QualityUnit::Candidate,
        "paragraph" => QualityUnit::Paragraph,
        "sentence" => QualityUnit::Sentence,
        _ => {
            return Err(QualityError::new(
                "quality.invalid_matcher",
                format!("{label} unit is invalid."),
            ));
        }
    };
    if kind == "literal" {
        strict_keys(raw, &label, &["kind", "value", "unit"])?;
        return Ok(QualityMatcher::Literal {
            value: nonempty_string(
                raw.get("value").unwrap_or(&Value::Null),
                &format!("{label} value"),
            )?,
            unit,
        });
    }
    if kind == "regex" {
        strict_keys(raw, &label, &["kind", "value", "unit", "flags"])?;
        let pattern = nonempty_string(
            raw.get("value").unwrap_or(&Value::Null),
            &format!("{label} value"),
        )?;
        let flags = raw
            .get("flags")
            .map(|v| {
                v.as_str().map(str::to_owned).ok_or_else(|| {
                    QualityError::new(
                        "quality.invalid_matcher",
                        format!("{label} flags must be a string."),
                    )
                })
            })
            .transpose()?;
        validate_regex_flags(flags.as_deref().unwrap_or(""), &label)?;
        compile_regress(&pattern, flags.as_deref().unwrap_or(""), &label)?;
        return Ok(QualityMatcher::Regex {
            value: pattern,
            unit,
            flags,
        });
    }
    if kind != "metric" {
        return Err(QualityError::new(
            "quality.invalid_matcher",
            format!("{label} kind is unsupported."),
        ));
    }
    strict_keys(raw, &label, &["kind", "unit", "metric"])?;
    let metric_label = format!("Detector rule {} metric", index + 1);
    let metric_raw = object_value(raw.get("metric").unwrap_or(&Value::Null), &metric_label)?;
    let signal_str = nonempty_string(
        metric_raw.get("signal").unwrap_or(&Value::Null),
        &format!("{metric_label} signal"),
    )?;
    let signal = QualityMetricSignal::parse(&signal_str).ok_or_else(|| {
        QualityError::new(
            "quality.invalid_metric",
            format!("{metric_label} signal is unsupported."),
        )
    })?;
    let operator = match nonempty_string(
        metric_raw.get("operator").unwrap_or(&Value::Null),
        &format!("{metric_label} operator"),
    )?
    .as_str()
    {
        "gte" => QualityMetricOperator::Gte,
        "gt" => QualityMetricOperator::Gt,
        "lte" => QualityMetricOperator::Lte,
        "lt" => QualityMetricOperator::Lt,
        _ => {
            return Err(QualityError::new(
                "quality.invalid_metric",
                format!("{metric_label} operator is unsupported."),
            ));
        }
    };
    let threshold = metric_raw
        .get("threshold")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_metric",
                format!("{metric_label} threshold is invalid."),
            )
        })?;

    if signal == QualityMetricSignal::EmDashPer100Chars {
        strict_keys(
            metric_raw,
            &metric_label,
            &["signal", "operator", "threshold"],
        )?;
        return Ok(QualityMatcher::Metric {
            unit,
            metric: QualityMetric {
                signal,
                operator,
                threshold,
                minimum_matches: None,
                minimum_core_matches: None,
                minimum_buckets: None,
                minimum_separators: None,
                exclude_dialogue: None,
                patterns: None,
            },
        });
    }

    if signal == QualityMetricSignal::PeriodPer100Chars {
        strict_keys(
            metric_raw,
            &metric_label,
            &[
                "signal",
                "operator",
                "threshold",
                "minimumMatches",
                "excludeDialogue",
            ],
        )?;
        if metric_raw.get("excludeDialogue") != Some(&Value::Bool(true)) {
            return Err(QualityError::new(
                "quality.invalid_metric",
                format!("{metric_label} must exclude dialogue."),
            ));
        }
        let minimum_matches = positive_integer(
            metric_raw.get("minimumMatches").unwrap_or(&Value::Null),
            &format!("{metric_label} minimumMatches"),
        )?;
        return Ok(QualityMatcher::Metric {
            unit,
            metric: QualityMetric {
                signal,
                operator,
                threshold,
                minimum_matches: Some(minimum_matches),
                minimum_core_matches: None,
                minimum_buckets: None,
                minimum_separators: None,
                exclude_dialogue: Some(true),
                patterns: None,
            },
        });
    }

    strict_keys(
        metric_raw,
        &metric_label,
        &[
            "signal",
            "operator",
            "threshold",
            "minimumMatches",
            "minimumCoreMatches",
            "minimumBuckets",
            "minimumSeparators",
            "excludeDialogue",
            "patterns",
        ],
    )?;
    let minimum_matches = positive_integer(
        metric_raw.get("minimumMatches").unwrap_or(&Value::Null),
        &format!("{metric_label} minimumMatches"),
    )?;
    if metric_raw.get("excludeDialogue") != Some(&Value::Bool(true)) {
        return Err(QualityError::new(
            "quality.invalid_metric",
            format!("{metric_label} must exclude dialogue."),
        ));
    }
    let patterns_raw = metric_raw
        .get("patterns")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty() && arr.len() <= MAX_METRIC_PATTERNS)
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_metric",
                format!("{metric_label} patterns must contain 1-{MAX_METRIC_PATTERNS} entries."),
            )
        })?;
    let mut patterns = Vec::with_capacity(patterns_raw.len());
    let mut pattern_ids = BTreeSet::new();
    for (p_idx, item) in patterns_raw.iter().enumerate() {
        let p = parse_metric_pattern(item, &format!("{metric_label} pattern {}", p_idx + 1))?;
        if !pattern_ids.insert(p.id.clone()) {
            return Err(QualityError::new(
                "quality.invalid_metric",
                format!("{metric_label} pattern ids must be unique."),
            ));
        }
        patterns.push(p);
    }
    let minimum_core_matches = optional_positive_integer(
        metric_raw.get("minimumCoreMatches"),
        &format!("{metric_label} minimumCoreMatches"),
    )?;
    let minimum_buckets = optional_positive_integer(
        metric_raw.get("minimumBuckets"),
        &format!("{metric_label} minimumBuckets"),
    )?;
    let minimum_separators = optional_positive_integer(
        metric_raw.get("minimumSeparators"),
        &format!("{metric_label} minimumSeparators"),
    )?;
    if signal == QualityMetricSignal::ReasoningChainPer1000Chars {
        if minimum_core_matches.is_none() || minimum_buckets.is_none() {
            return Err(QualityError::new(
                "quality.invalid_metric",
                format!("{metric_label} requires minimumCoreMatches and minimumBuckets."),
            ));
        }
        if !patterns.iter().any(|p| p.core == Some(true)) {
            return Err(QualityError::new(
                "quality.invalid_metric",
                format!("{metric_label} requires a core pattern."),
            ));
        }
    }
    if signal == QualityMetricSignal::ActionListVerbsPerParagraph && minimum_separators.is_none() {
        return Err(QualityError::new(
            "quality.invalid_metric",
            format!("{metric_label} requires minimumSeparators."),
        ));
    }

    Ok(QualityMatcher::Metric {
        unit,
        metric: QualityMetric {
            signal,
            operator,
            threshold,
            minimum_matches: Some(minimum_matches),
            minimum_core_matches,
            minimum_buckets,
            minimum_separators,
            exclude_dialogue: Some(true),
            patterns: Some(patterns),
        },
    })
}

fn parse_metric_pattern(value: &Value, label: &str) -> Result<QualityMetricPattern, QualityError> {
    let raw = object_value(value, label)?;
    strict_keys(raw, label, &["id", "value", "flags", "core"])?;
    let id = nonempty_string(
        raw.get("id").unwrap_or(&Value::Null),
        &format!("{label} id"),
    )?;
    if !id.as_bytes()[0].is_ascii_lowercase()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(QualityError::new(
            "quality.invalid_metric_pattern",
            format!("{label} id must be kebab-case."),
        ));
    }
    let pattern = nonempty_string(
        raw.get("value").unwrap_or(&Value::Null),
        &format!("{label} value"),
    )?;
    if pattern.encode_utf16().count() > MAX_METRIC_PATTERN_LEN {
        return Err(QualityError::new(
            "quality.invalid_metric_pattern",
            format!("{label} exceeds the pattern length limit."),
        ));
    }
    let flags = raw
        .get("flags")
        .map(|v| {
            v.as_str().map(str::to_owned).ok_or_else(|| {
                QualityError::new(
                    "quality.invalid_metric_pattern",
                    format!("{label} flags must be a string."),
                )
            })
        })
        .transpose()?;
    let flags_str = flags.as_deref().unwrap_or("");
    validate_regex_flags(flags_str, label)?;
    let core = raw
        .get("core")
        .map(|v| {
            v.as_bool().ok_or_else(|| {
                QualityError::new(
                    "quality.invalid_metric_pattern",
                    format!("{label} core must be a boolean."),
                )
            })
        })
        .transpose()?;
    assert_safe_metric_pattern(&pattern, flags_str, label)?;
    Ok(QualityMetricPattern {
        id,
        value: pattern,
        flags,
        core,
    })
}

fn validate_regex_flags(flags: &str, label: &str) -> Result<(), QualityError> {
    let mut seen = BTreeSet::new();
    if !flags
        .bytes()
        .all(|flag| b"dimsuv".contains(&flag) && seen.insert(flag))
        || (seen.contains(&b'u') && seen.contains(&b'v'))
    {
        return Err(QualityError::new(
            "quality.invalid_regex_flags",
            format!("{label} regex flags are unsupported."),
        ));
    }
    Ok(())
}

fn compile_regress(pattern: &str, flags: &str, label: &str) -> Result<Regex, QualityError> {
    let parsed_flags = Flags {
        no_opt: true,
        ..Flags::from(flags)
    };
    Regex::with_flags(pattern, parsed_flags).map_err(|error| {
        QualityError::new(
            "quality.invalid_regex",
            format!("{label} regex is invalid: {error}"),
        )
    })
}

fn assert_safe_metric_pattern(pattern: &str, flags: &str, label: &str) -> Result<(), QualityError> {
    bounded_metric_pattern(pattern, label)?;
    let compiled = compile_regress(pattern, flags, label)?;
    if compiled.find("").is_some() {
        return Err(QualityError::new(
            "quality.unsafe_regex",
            format!("{label} is invalid: pattern must not match empty text."),
        ));
    }
    let consuming = without_lookarounds(pattern, label)?;
    let hir = regex_syntax::ParserBuilder::new()
        .nest_limit(64)
        .build()
        .parse(&consuming)
        .map_err(|error| {
            QualityError::new(
                "quality.unsafe_regex",
                format!("{label} is invalid: {error}"),
            )
        })?;
    if hir.properties().minimum_len().is_none_or(|len| len == 0) {
        return Err(QualityError::new(
            "quality.unsafe_regex",
            format!("{label} must consume at least one character."),
        ));
    }
    if nested_repetition(&hir, false) {
        return Err(QualityError::new(
            "quality.unsafe_regex",
            format!("{label} contains nested repeating quantifiers."),
        ));
    }
    Ok(())
}

fn without_lookarounds(source: &str, label: &str) -> Result<String, QualityError> {
    let bytes = source.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    let mut in_set = false;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            let pair = bytes.get(index..index + 2).ok_or_else(|| {
                QualityError::new(
                    "quality.unsafe_regex",
                    format!("{label} has trailing escape."),
                )
            })?;
            output.extend_from_slice(pair);
            index += 2;
            continue;
        }
        let tail = &bytes[index..];
        if !in_set
            && [b"(?=".as_slice(), b"(?!", b"(?<=", b"(?<!"]
                .iter()
                .any(|head| tail.starts_with(head))
        {
            index += lookaround_end(tail, label)?;
            output.extend_from_slice(b"(?:)");
            continue;
        }
        match bytes[index] {
            b'[' => in_set = true,
            b']' => in_set = false,
            _ => {}
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(output)
        .map_err(|_| QualityError::new("quality.unsafe_regex", format!("{label} is not UTF-8.")))
}

fn lookaround_end(tail: &[u8], label: &str) -> Result<usize, QualityError> {
    let mut groups = 0usize;
    let mut escaped = false;
    let mut in_set = false;
    for (index, byte) in tail.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'[' => in_set = true,
            b']' => in_set = false,
            b'(' if !in_set => groups += 1,
            b')' if !in_set => {
                groups -= 1;
                if groups == 0 {
                    return Ok(index + 1);
                }
            }
            _ => {}
        }
    }
    Err(QualityError::new(
        "quality.unsafe_regex",
        format!("{label} has unclosed lookaround."),
    ))
}

fn nested_repetition(expression: &regex_syntax::hir::Hir, quantified: bool) -> bool {
    use regex_syntax::hir::HirKind;
    match expression.kind() {
        HirKind::Repetition(repetition) => {
            (quantified && repetition.max != Some(0))
                || nested_repetition(&repetition.sub, repetition.max.is_none_or(|max| max > 1))
        }
        HirKind::Capture(group) => nested_repetition(&group.sub, quantified),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => {
            parts.iter().any(|part| nested_repetition(part, quantified))
        }
        _ => false,
    }
}

fn bounded_metric_pattern(pattern: &str, label: &str) -> Result<(), QualityError> {
    let mut tokens = pattern.bytes().peekable();
    let mut in_set = false;
    let mut previous = None;
    let mut choices = 1_usize;
    let mut branches = 1_usize;
    let mut quantifiers = 0_usize;
    while let Some(byte) = tokens.next() {
        let count = match byte {
            b'\\' => {
                let escaped = tokens.next().ok_or_else(|| {
                    QualityError::new("quality.unsafe_regex", format!("{label} trailing escape."))
                })?;
                if !in_set && (escaped.is_ascii_digit() || escaped == b'k') {
                    return Err(QualityError::new(
                        "quality.unsafe_regex",
                        format!("{label} backreferences are not allowed."),
                    ));
                }
                1
            }
            b'[' => {
                in_set = true;
                1
            }
            b']' => {
                in_set = false;
                1
            }
            b'*' | b'+' if !in_set => {
                return Err(QualityError::new(
                    "quality.unsafe_regex",
                    format!("{label} unbounded quantifiers are not allowed."),
                ));
            }
            b'?' if !in_set && previous != Some(b'(') => 2,
            b'|' if !in_set => {
                branches += 1;
                1
            }
            b'{' if !in_set && tokens.peek().is_some_and(u8::is_ascii_digit) => {
                let bound: Vec<u8> = tokens.by_ref().take_while(|b| *b != b'}').collect();
                let bound = std::str::from_utf8(&bound).map_err(|_| {
                    QualityError::new(
                        "quality.unsafe_regex",
                        format!("{label} invalid repetition."),
                    )
                })?;
                let upper = bound
                    .rsplit(',')
                    .next()
                    .and_then(|part| part.parse::<usize>().ok())
                    .filter(|value| *value <= MAX_METRIC_PATTERN_REPETITION)
                    .ok_or_else(|| {
                        QualityError::new(
                            "quality.unsafe_regex",
                            format!("{label} repetition upper bound exceeds {MAX_METRIC_PATTERN_REPETITION}."),
                        )
                    })?;
                upper + 1
            }
            _ => 1,
        };
        if count > 1 {
            choices = choices.checked_mul(count).ok_or_else(|| {
                QualityError::new(
                    "quality.unsafe_regex",
                    format!("{label} backtracking combinations overflowed."),
                )
            })?;
            quantifiers += 1;
        }
        if choices > MAX_METRIC_PATTERN_COMBINATIONS
            || branches > MAX_METRIC_PATTERN_BRANCHES
            || quantifiers > MAX_METRIC_PATTERN_QUANTIFIERS
        {
            return Err(QualityError::new(
                "quality.unsafe_regex",
                format!("{label} exceeds regex safety limits."),
            ));
        }
        previous = Some(byte);
    }
    Ok(())
}

fn validate_published_schemas(
    manifest: &QualityRulePackManifest,
    cached: &BTreeMap<String, Vec<u8>>,
) -> Result<(), QualityError> {
    let mut expected = vec![
        ("schemas/rule-pack.schema.json", "Rule Pack Manifest v1"),
        ("schemas/detector-rules.schema.json", "Detector Rules v1"),
        (
            "schemas/host-conformance-case.schema.json",
            "Rule Host Conformance Case v1",
        ),
    ];
    if manifest
        .required_capabilities
        .iter()
        .any(|c| c == SEMANTIC_JUDGE_CAPABILITY)
    {
        expected.push(("schemas/judge-rules.schema.json", "Judge Rules v1"));
        expected.push(("schemas/judge-result.schema.json", "Judge Result v1"));
    }
    if manifest
        .required_capabilities
        .iter()
        .any(|c| c == SEMANTIC_REWRITE_POLICY_CAPABILITY)
    {
        expected.push((
            "schemas/semantic-rewrite-policy.schema.json",
            "Semantic Rewrite Policy v1",
        ));
    }
    for (path, title) in expected {
        let bytes = cached.get(path).ok_or_else(|| {
            QualityError::new(
                "quality.missing_schema",
                format!("Rule Pack is missing published schema {path}."),
            )
        })?;
        let schema: Value = serde_json::from_slice(bytes).map_err(|error| {
            QualityError::new(
                "quality.invalid_schema",
                format!("Cannot parse published schema {path}: {error}"),
            )
        })?;
        if schema["$schema"] != "https://json-schema.org/draft/2020-12/schema"
            || schema["title"] != title
            || schema["type"] != "object"
            || schema["additionalProperties"] != false
            || !schema["required"].is_array()
        {
            return Err(QualityError::new(
                "quality.invalid_schema",
                format!("Published schema {path} has an unsupported contract."),
            ));
        }
    }
    Ok(())
}

fn resolve_contained(root: &Path, rel: &str, label: &str) -> Result<PathBuf, QualityError> {
    if !is_safe_artifact_path(rel) {
        return Err(QualityError::new(
            "quality.unsafe_path",
            format!("Unsafe {label} path: {rel}."),
        ));
    }
    let mut path = root.to_path_buf();
    for segment in rel.split('/') {
        path.push(segment);
    }
    Ok(path)
}

fn is_safe_artifact_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|segment| {
            !matches!(segment, "" | "." | "..")
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        })
}

fn is_projection_path(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|locale| {
            !locale.is_empty()
                && locale
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn parse_maturity(value: &Value, label: &str) -> Result<QualityMaturity, QualityError> {
    match nonempty_string(value, label)?.as_str() {
        "stable" => Ok(QualityMaturity::Stable),
        "experimental" => Ok(QualityMaturity::Experimental),
        _ => Err(QualityError::new(
            "quality.invalid_maturity",
            format!("{label} is invalid."),
        )),
    }
}

fn strict_object<'a>(
    value: &'a Value,
    label: &str,
    keys: &[&str],
) -> Result<&'a JsonObject, QualityError> {
    let raw = object_value(value, label)?;
    strict_keys(raw, label, keys)?;
    for key in keys {
        if !raw.contains_key(*key) {
            return Err(QualityError::new(
                "quality.missing_field",
                format!("{label} is missing {key}."),
            ));
        }
    }
    Ok(raw)
}

fn strict_keys(raw: &JsonObject, label: &str, keys: &[&str]) -> Result<(), QualityError> {
    if let Some(extra) = raw.keys().find(|k| !keys.contains(&k.as_str())) {
        return Err(QualityError::new(
            "quality.unknown_field",
            format!("{label} contains unknown field {extra}."),
        ));
    }
    Ok(())
}

fn object_value<'a>(value: &'a Value, label: &str) -> Result<&'a JsonObject, QualityError> {
    value.as_object().ok_or_else(|| {
        QualityError::new(
            "quality.invalid_type",
            format!("{label} must be an object."),
        )
    })
}

fn nonempty_string(value: &Value, label: &str) -> Result<String, QualityError> {
    value
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_type",
                format!("{label} must be a non-empty string."),
            )
        })
}

fn string_list(value: &Value, label: &str) -> Result<Vec<String>, QualityError> {
    let arr = value.as_array().ok_or_else(|| {
        QualityError::new(
            "quality.invalid_type",
            format!("{label} must be a list of non-empty strings."),
        )
    })?;
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = BTreeSet::new();
    for item in arr {
        let s = nonempty_string(item, label)?;
        if !seen.insert(s.clone()) {
            return Err(QualityError::new(
                "quality.duplicate_entry",
                format!("{label} must contain unique values."),
            ));
        }
        out.push(s);
    }
    Ok(out)
}

fn positive_integer(value: &Value, label: &str) -> Result<usize, QualityError> {
    value
        .as_u64()
        .filter(|v| *v >= 1)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_integer",
                format!("{label} must be a positive integer."),
            )
        })
}

fn optional_positive_integer(
    value: Option<&Value>,
    label: &str,
) -> Result<Option<usize>, QualityError> {
    value.map(|v| positive_integer(v, label)).transpose()
}

fn non_negative_integer(value: &Value, label: &str) -> Result<usize, QualityError> {
    value
        .as_u64()
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_integer",
                format!("{label} must be a non-negative integer."),
            )
        })
}

fn hash_value(value: &Value, label: &str) -> Result<String, QualityError> {
    let hash = nonempty_string(value, label)?;
    if !is_sha256_hex(&hash) {
        return Err(QualityError::new(
            "quality.invalid_hash",
            format!("{label} must be a SHA-256 hash."),
        ));
    }
    Ok(hash)
}

fn is_zero_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b == b'0')
}

fn is_kebab_case(value: &str) -> bool {
    !value.is_empty()
        && value.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn is_semver(value: &str) -> bool {
    let (main, suffix) = value
        .split_once(['-', '+'])
        .map_or((value, None), |(main, suffix)| (main, Some(suffix)));
    let mut parts = main.split('.');
    let valid_nums = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    });
    valid_nums
        && parts.next().is_none()
        && suffix.is_none_or(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        })
}
