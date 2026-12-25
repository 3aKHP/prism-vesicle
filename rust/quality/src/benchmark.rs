use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    thread,
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vesicle_agent_loop::provider::{ProviderAdapter, ResponseUsage};

use crate::{
    judge::{
        MAX_QUALITY_JUDGE_OUTPUT_TOKENS, QualityJudgeRequestOptions, QualityJudgeVerdict,
        run_quality_judge,
    },
    types::{
        QualityCandidateType, QualityError, QualityJudgeStatus, QualityRuntimeContext,
        QualityTargetKind, is_sha256_hex, sha256_hex,
    },
};

const BENCHMARK_VERSION: &str = "1";

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkCase {
    pub case_id: String,
    pub text: String,
    pub candidate_sha256: String,
    pub target_type: String,
    pub genre: String,
    pub model_family: String,
    pub length_bucket: String,
    pub pov: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_verdict: Option<QualityJudgeVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_rule_ids: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkPricing {
    pub input_usd_per_million_tokens: f64,
    pub output_usd_per_million_tokens: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkGoNoGo {
    pub minimum_recall: f64,
    pub maximum_false_rewrite_rate: f64,
    pub minimum_agreement: f64,
    pub maximum_invalid_rate: f64,
    pub maximum_p95_latency_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkEarlyStop {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_evaluations: Option<usize>,
    pub invalid_rate: f64,
    pub timeout_rate: f64,
    pub false_rewrite_rate: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkPolicy {
    pub repeats_per_case: usize,
    pub confidence_interval: String,
    pub major_slices: Vec<String>,
    pub minimum_slice_n: usize,
    pub request_cap: usize,
    pub token_cap: usize,
    pub cost_cap_usd: f64,
    pub max_input_tokens_per_request: usize,
    pub judge_timeout_ms: u32,
    pub minimum_interval_ms: u64,
    pub go_no_go: QualityBenchmarkGoNoGo,
    pub early_stop: QualityBenchmarkEarlyStop,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkPlanModel {
    pub provider_alias: String,
    pub model_id: String,
    pub pricing: QualityBenchmarkPricing,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkPlan {
    pub schema: String,
    pub run_id: String,
    pub policy: QualityBenchmarkPolicy,
    pub models: Vec<QualityBenchmarkPlanModel>,
}

pub struct QualityBenchmarkModel<'a> {
    pub provider_alias: String,
    pub protocol: String,
    pub model_id: String,
    pub provider: &'a mut dyn ProviderAdapter,
    pub pricing: QualityBenchmarkPricing,
    pub temperature_supported: Option<bool>,
    pub reasoning_tier_supported: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkModelRef {
    pub provider_alias: String,
    pub protocol: String,
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkSlice {
    pub target_type: String,
    pub genre: String,
    pub model_family: String,
    pub length_bucket: String,
    pub pov: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkEvalResult {
    pub status: QualityJudgeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<QualityJudgeVerdict>,
    pub rule_ids: Vec<String>,
    pub duration_ms: f64,
    pub request_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<ResponseUsage>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkCharge {
    pub reserved_tokens: usize,
    pub charged_tokens: usize,
    pub charged_usd: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkEvaluation {
    pub schema: String,
    pub run_id: String,
    pub plan_sha256: String,
    pub model: QualityBenchmarkModelRef,
    pub case_id: String,
    pub repeat: usize,
    pub candidate_sha256: String,
    pub slice: QualityBenchmarkSlice,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_verdict: Option<QualityJudgeVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_rule_ids: Option<Vec<String>>,
    pub result: QualityBenchmarkEvalResult,
    pub charge: QualityBenchmarkCharge,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkMetric {
    pub value: f64,
    pub numerator: usize,
    pub denominator: usize,
    pub wilson95_low: f64,
    pub wilson95_high: f64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkStopped {
    pub model: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QualityBenchmarkRunResult {
    pub report: Value,
    pub evaluations: Vec<QualityBenchmarkEvaluation>,
    pub stopped_early: Vec<QualityBenchmarkStopped>,
}

pub struct QualityBenchmarkIdentity<'a> {
    pub vesicle_commit: &'a str,
    pub corpus_sha256: &'a str,
    pub runtime: &'a QualityRuntimeContext,
}

pub struct RunQualityBenchmarkOptions<'a> {
    /// Explicit authorization gate matching `vesicle quality benchmark --allow-live`.
    /// Must be `true` before any provider call is permitted.
    pub allow_live: bool,
    pub run_id: &'a str,
    pub output_path: &'a Path,
    pub cases: &'a [QualityBenchmarkCase],
    pub models: Vec<QualityBenchmarkModel<'a>>,
    pub identity: QualityBenchmarkIdentity<'a>,
    pub policy: &'a QualityBenchmarkPolicy,
}

pub fn parse_benchmark_plan(source: &str) -> Result<QualityBenchmarkPlan, QualityError> {
    let plan: QualityBenchmarkPlan = serde_json::from_str(source).map_err(|error| {
        QualityError::new(
            "quality.invalid_benchmark_plan",
            format!("Benchmark plan is not valid JSON: {error}"),
        )
    })?;
    if plan.schema != "quality-judge-benchmark-plan/v1"
        || plan.run_id.is_empty()
        || plan.models.is_empty()
    {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark plan is missing required fields.",
        ));
    }
    for model in &plan.models {
        if model.provider_alias.is_empty()
            || model.model_id.is_empty()
            || !model.pricing.input_usd_per_million_tokens.is_finite()
            || !model.pricing.output_usd_per_million_tokens.is_finite()
            || model.pricing.input_usd_per_million_tokens < 0.0
            || model.pricing.output_usd_per_million_tokens < 0.0
        {
            return Err(QualityError::new(
                "quality.invalid_benchmark_plan",
                "Benchmark plan contains an invalid model or pricing entry.",
            ));
        }
    }
    Ok(plan)
}

pub fn parse_benchmark_corpus(
    source: &str,
    path_label: &str,
) -> Result<Vec<QualityBenchmarkCase>, QualityError> {
    let mut entries = Vec::new();
    for (index, line) in source.split('\n').enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let raw: Value = serde_json::from_str(trimmed).map_err(|_| {
            QualityError::new(
                "quality.invalid_corpus",
                format!("Corpus {path_label} line {} is not JSON.", index + 1),
            )
        })?;
        let Some(obj) = raw.as_object() else {
            return Err(QualityError::new(
                "quality.invalid_corpus",
                format!("Corpus {path_label} line {} must be an object.", index + 1),
            ));
        };
        let label = format!("{path_label} line {}", index + 1);
        let text = req_str(obj.get("text"), &format!("{label} text"))?;
        let computed = sha256_hex(text.as_bytes());
        let candidate_sha256 = match obj.get("candidateSha256").and_then(Value::as_str) {
            Some(h) => h.to_owned(),
            None => computed.clone(),
        };
        if !is_sha256_hex(&candidate_sha256) || candidate_sha256 != computed {
            return Err(QualityError::new(
                "quality.invalid_corpus",
                format!("{label} has an invalid candidateSha256."),
            ));
        }
        let expected_verdict = match obj.get("expectedVerdict") {
            None | Some(Value::Null) => None,
            Some(v) => match v.as_str() {
                Some("pass") => Some(QualityJudgeVerdict::Pass),
                Some("rewrite") => Some(QualityJudgeVerdict::Rewrite),
                _ => {
                    return Err(QualityError::new(
                        "quality.invalid_corpus",
                        format!("{label} expectedVerdict is invalid."),
                    ));
                }
            },
        };
        let expected_rule_ids = match obj.get("expectedRuleIds") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let arr = v.as_array().ok_or_else(|| {
                    QualityError::new(
                        "quality.invalid_corpus",
                        format!("{label} expectedRuleIds must be a string list."),
                    )
                })?;
                let mut set = BTreeSet::new();
                for item in arr {
                    let id = req_str(Some(item), &format!("{label} expectedRuleIds"))?;
                    set.insert(id);
                }
                Some(set.into_iter().collect::<Vec<_>>())
            }
        };
        if (expected_verdict == Some(QualityJudgeVerdict::Pass)
            && expected_rule_ids.as_ref().is_some_and(|r| !r.is_empty()))
            || (expected_verdict == Some(QualityJudgeVerdict::Rewrite)
                && expected_rule_ids.as_ref().is_none_or(Vec::is_empty))
            || (expected_verdict.is_none() && expected_rule_ids.is_some())
        {
            return Err(QualityError::new(
                "quality.invalid_corpus",
                format!("{label} has inconsistent expected verdict and rules."),
            ));
        }
        let case_id = req_str(
            obj.get("caseId").or_else(|| obj.get("name")),
            &format!("{label} case id"),
        )?;
        entries.push(QualityBenchmarkCase {
            case_id,
            text,
            candidate_sha256,
            target_type: req_str(obj.get("targetType"), &format!("{label} targetType"))?,
            genre: req_str(obj.get("genre"), &format!("{label} genre"))?,
            model_family: req_str(obj.get("modelFamily"), &format!("{label} modelFamily"))?,
            length_bucket: req_str(obj.get("lengthBucket"), &format!("{label} lengthBucket"))?,
            pov: req_str(obj.get("pov"), &format!("{label} pov"))?,
            expected_verdict,
            expected_rule_ids,
        });
    }
    if entries.is_empty() {
        return Err(QualityError::new(
            "quality.empty_corpus",
            format!("Corpus {path_label} is empty."),
        ));
    }
    Ok(entries)
}

pub fn run_quality_benchmark(
    mut options: RunQualityBenchmarkOptions<'_>,
) -> Result<QualityBenchmarkRunResult, QualityError> {
    if !options.allow_live {
        return Err(QualityError::new(
            "quality.benchmark_authorization_required",
            "Refusing provider calls without explicit authorization (--allow-live). Benchmark runs may incur provider charges.",
        ));
    }
    validate_options(&options)?;
    let contract = options.identity.runtime.judge.as_ref().ok_or_else(|| {
        QualityError::new(
            "quality.missing_judge_contract",
            "The active verified Harness does not provide a Semantic Judge contract.",
        )
    })?;
    let plan_sha256 = benchmark_plan_hash(&options);
    let mut evaluations =
        read_benchmark_evaluations(options.output_path, options.run_id, &plan_sha256)?;
    let mut completed: BTreeSet<String> = evaluations.iter().map(evaluation_key).collect();
    let mut stopped_early = Vec::new();
    let mut last_request_at: Option<Instant> = None;

    if let Some(parent) = options.output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|error| {
            QualityError::new(
                "quality.benchmark_io",
                format!("Cannot create benchmark output directory: {error}"),
            )
        })?;
    }

    let model_refs: Vec<QualityBenchmarkModelRef> = options
        .models
        .iter()
        .map(|m| QualityBenchmarkModelRef {
            provider_alias: m.provider_alias.clone(),
            protocol: m.protocol.clone(),
            model_id: m.model_id.clone(),
        })
        .collect();

    for model in &mut options.models {
        let m_ref = QualityBenchmarkModelRef {
            provider_alias: model.provider_alias.clone(),
            protocol: model.protocol.clone(),
            model_id: model.model_id.clone(),
        };
        let mut model_stopped = false;
        for item in options.cases {
            for repeat in 1..=options.policy.repeats_per_case {
                let key = evaluation_key_parts(&m_ref, &item.case_id, repeat);
                if model_stopped || completed.contains(&key) {
                    continue;
                }
                if let Some(reason) =
                    budget_reservation_reason(&evaluations, &model.pricing, options.policy)
                {
                    stopped_early.push(QualityBenchmarkStopped {
                        model: model_key(&m_ref),
                        reason: reason.into(),
                    });
                    model_stopped = true;
                    continue;
                }
                if let Some(last) = last_request_at {
                    let min_interval = Duration::from_millis(options.policy.minimum_interval_ms);
                    let elapsed = last.elapsed();
                    if elapsed < min_interval {
                        thread::sleep(min_interval - elapsed);
                    }
                }
                last_request_at = Some(Instant::now());

                let candidate_type = candidate_type_for_target(&item.target_type)?;
                let judged = run_quality_judge(
                    model.provider,
                    &QualityJudgeRequestOptions {
                        provider_id: &model.provider_alias,
                        model: &model.model_id,
                        contract,
                        candidate_type,
                        target_kind: QualityTargetKind::AssistantResponse,
                        content: &item.text,
                        timeout_ms: Some(options.policy.judge_timeout_ms),
                        temperature_supported: model.temperature_supported,
                        reasoning_tier_supported: model.reasoning_tier_supported,
                    },
                );
                let charge = charge_for_result(
                    judged.usage.as_ref(),
                    judged.request_count,
                    &model.pricing,
                    options.policy,
                );
                let mut rule_ids: Vec<String> =
                    judged.findings.iter().map(|f| f.rule_id.clone()).collect();
                rule_ids.sort();
                let verdict = (judged.status == QualityJudgeStatus::Valid).then_some(
                    if judged.findings.is_empty() {
                        QualityJudgeVerdict::Pass
                    } else {
                        QualityJudgeVerdict::Rewrite
                    },
                );
                let eval = QualityBenchmarkEvaluation {
                    schema: "quality-judge-benchmark-evaluation/v1".into(),
                    run_id: options.run_id.to_owned(),
                    plan_sha256: plan_sha256.clone(),
                    model: m_ref.clone(),
                    case_id: item.case_id.clone(),
                    repeat,
                    candidate_sha256: item.candidate_sha256.clone(),
                    slice: QualityBenchmarkSlice {
                        target_type: item.target_type.clone(),
                        genre: item.genre.clone(),
                        model_family: item.model_family.clone(),
                        length_bucket: item.length_bucket.clone(),
                        pov: item.pov.clone(),
                    },
                    expected_verdict: item.expected_verdict,
                    expected_rule_ids: item.expected_rule_ids.clone().map(|mut v| {
                        v.sort();
                        v
                    }),
                    result: QualityBenchmarkEvalResult {
                        status: judged.status,
                        verdict,
                        rule_ids,
                        duration_ms: (judged.duration_ms * 1_000.0).round() / 1_000.0,
                        request_count: judged.request_count,
                        usage: judged.usage.map(|u| rounded_usage(&u)),
                    },
                    charge,
                };
                append_evaluation_line(options.output_path, &eval)?;
                completed.insert(evaluation_key(&eval));
                evaluations.push(eval);

                let model_evals: Vec<&QualityBenchmarkEvaluation> = evaluations
                    .iter()
                    .filter(|e| model_key(&e.model) == model_key(&m_ref))
                    .collect();
                if let Some(reason) = early_stop_reason(&model_evals, options.policy) {
                    stopped_early.push(QualityBenchmarkStopped {
                        model: model_key(&m_ref),
                        reason: reason.into(),
                    });
                    model_stopped = true;
                }
            }
        }
    }

    let report = quality_benchmark_report(
        options.run_id,
        &options.identity,
        options.policy,
        &model_refs,
        &evaluations,
        &stopped_early,
    )?;

    Ok(QualityBenchmarkRunResult {
        report,
        evaluations,
        stopped_early,
    })
}

pub fn read_benchmark_evaluations(
    path: &Path,
    run_id: &str,
    plan_sha256: &str,
) -> Result<Vec<QualityBenchmarkEvaluation>, QualityError> {
    let source = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(QualityError::new(
                "quality.benchmark_io",
                format!("Cannot read benchmark output: {error}"),
            ));
        }
    };
    if source.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    let mut seen = BTreeSet::new();
    for (index, line) in source.split('\n').enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let record: QualityBenchmarkEvaluation = serde_json::from_str(trimmed).map_err(|_| {
            QualityError::new(
                "quality.invalid_benchmark_output",
                format!("Benchmark output line {} is invalid.", index + 1),
            )
        })?;
        if record.schema != "quality-judge-benchmark-evaluation/v1"
            || record.result.status == QualityJudgeStatus::NotRun
            || record.repeat < 1
            || record.case_id.is_empty()
            || !is_sha256_hex(&record.candidate_sha256)
            || record.model.provider_alias.is_empty()
            || record.model.model_id.is_empty()
        {
            return Err(QualityError::new(
                "quality.invalid_benchmark_output",
                format!(
                    "Benchmark output line {} has an invalid schema, status, or identity field.",
                    index + 1
                ),
            ));
        }
        if record.run_id != run_id || record.plan_sha256 != plan_sha256 {
            return Err(QualityError::new(
                "quality.benchmark_plan_mismatch",
                "Benchmark output belongs to a different run plan; choose a new output path.",
            ));
        }
        let key = evaluation_key(&record);
        if !seen.insert(key.clone()) {
            return Err(QualityError::new(
                "quality.duplicate_benchmark_evaluation",
                format!("Benchmark output contains duplicate evaluation {key}."),
            ));
        }
        records.push(record);
    }
    Ok(records)
}

pub fn quality_benchmark_report(
    run_id: &str,
    identity: &QualityBenchmarkIdentity<'_>,
    policy: &QualityBenchmarkPolicy,
    models: &[QualityBenchmarkModelRef],
    evaluations: &[QualityBenchmarkEvaluation],
    stopped_early: &[QualityBenchmarkStopped],
) -> Result<Value, QualityError> {
    let report_id = report_identity(identity)?;
    let now = DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true);
    let model_reports: Vec<Value> = models
        .iter()
        .map(|model| {
            let entries: Vec<&QualityBenchmarkEvaluation> = evaluations
                .iter()
                .filter(|e| model_key(&e.model) == model_key(model))
                .collect();
            build_model_report(model, &entries, policy, stopped_early)
        })
        .collect();

    Ok(json!({
        "schema": "quality-judge-benchmark-report/v1",
        "benchmarkVersion": BENCHMARK_VERSION,
        "runId": run_id,
        "createdAt": now,
        "identity": report_id,
        "policy": {
            "repeatsPerCase": policy.repeats_per_case,
            "confidenceInterval": policy.confidence_interval,
            "majorSlices": policy.major_slices,
            "minimumSliceN": policy.minimum_slice_n,
            "requestCap": policy.request_cap,
            "tokenCap": policy.token_cap,
            "costCap": policy.cost_cap_usd,
            "judgeTimeoutMs": policy.judge_timeout_ms,
            "goNoGo": policy.go_no_go,
            "earlyStop": policy.early_stop,
        },
        "models": model_reports,
        "privacy": {
            "containsRawResponses": false,
            "containsCandidateText": false,
            "modelIdentityIsUserDeclared": true,
        }
    }))
}

fn build_model_report(
    model: &QualityBenchmarkModelRef,
    evaluations: &[&QualityBenchmarkEvaluation],
    policy: &QualityBenchmarkPolicy,
    stopped_early: &[QualityBenchmarkStopped],
) -> Value {
    let metrics = metrics_for(evaluations);
    let known_count = evaluations
        .iter()
        .filter(|e| e.expected_verdict.is_some())
        .count();
    let mut failure_case_ids: BTreeSet<&str> = BTreeSet::new();
    for item in evaluations {
        if item.result.status != QualityJudgeStatus::Valid
            || item
                .expected_verdict
                .is_some_and(|exp| predicted_verdict(item) != Some(exp))
        {
            failure_case_ids.insert(&item.case_id);
        }
    }
    let durations: Vec<f64> = evaluations.iter().map(|e| e.result.duration_ms).collect();
    let (avg, p50, p95) = latency_summary(&durations);
    let slices = slice_reports(evaluations, policy);
    let stopped_reasons: Vec<String> = stopped_early
        .iter()
        .filter(|s| s.model == model_key(model))
        .map(|s| s.reason.clone())
        .collect();
    let mut reasons = decision_reasons(&metrics, known_count, p95, policy, &stopped_reasons);
    for slice in &slices {
        let dim = slice["dimension"].as_str().unwrap_or_default();
        let val = slice["value"].as_str().unwrap_or_default();
        let count = slice["sampleCount"].as_u64().unwrap_or(0) as usize;
        let label = format!("slice {dim}={val}");
        if count < policy.minimum_slice_n {
            reasons.push(format!("{label} is below minimum sample count"));
        } else if let Ok(slice_metrics) = serde_json::from_value::<
            BTreeMap<String, QualityBenchmarkMetric>,
        >(slice["metrics"].clone())
        {
            for r in threshold_reasons(&slice_metrics, policy) {
                reasons.push(format!("{label}: {r}"));
            }
        }
    }
    let decision = if reasons.is_empty() {
        "pass"
    } else if known_count == 0 {
        "inconclusive"
    } else {
        "fail"
    };

    let cases_count: BTreeSet<&str> = evaluations.iter().map(|e| e.case_id.as_str()).collect();
    let total_requests: usize = evaluations.iter().map(|e| e.result.request_count).sum();
    let repairs = evaluations
        .iter()
        .filter(|e| e.result.request_count == 2)
        .count();
    let pass_count = evaluations
        .iter()
        .filter(|e| predicted_verdict(e) == Some(QualityJudgeVerdict::Pass))
        .count();
    let rewrite_count = evaluations
        .iter()
        .filter(|e| predicted_verdict(e) == Some(QualityJudgeVerdict::Rewrite))
        .count();
    let (input_tokens, output_tokens, total_tokens) = usage_totals(evaluations);

    json!({
        "providerAlias": model.provider_alias,
        "protocol": model.protocol,
        "modelId": model.model_id,
        "requestPolicy": { "temperature": 0, "maxTokens": MAX_QUALITY_JUDGE_OUTPUT_TOKENS },
        "sampleCounts": {
            "cases": cases_count.len(),
            "evaluations": evaluations.len(),
            "requests": total_requests,
            "repairs": repairs,
            "pass": pass_count,
            "rewrite": rewrite_count,
        },
        "metrics": metrics,
        "usage": {
            "inputTokens": input_tokens,
            "outputTokens": output_tokens,
            "totalTokens": total_tokens,
        },
        "latencyMs": { "average": avg, "p50": p50, "p95": p95 },
        "slices": slices,
        "failureCaseIds": failure_case_ids.into_iter().collect::<Vec<_>>(),
        "decision": decision,
        "decisionReasons": reasons,
    })
}

fn metrics_for(
    evaluations: &[&QualityBenchmarkEvaluation],
) -> BTreeMap<String, QualityBenchmarkMetric> {
    let known: Vec<&&QualityBenchmarkEvaluation> = evaluations
        .iter()
        .filter(|e| e.expected_verdict.is_some())
        .collect();
    let expected_rewrite: Vec<&&QualityBenchmarkEvaluation> = known
        .iter()
        .copied()
        .filter(|e| e.expected_verdict == Some(QualityJudgeVerdict::Rewrite))
        .collect();
    let expected_pass: Vec<&&QualityBenchmarkEvaluation> = known
        .iter()
        .copied()
        .filter(|e| e.expected_verdict == Some(QualityJudgeVerdict::Pass))
        .collect();
    let valid: Vec<&&QualityBenchmarkEvaluation> = evaluations
        .iter()
        .filter(|e| e.result.status == QualityJudgeStatus::Valid)
        .collect();

    let mut map = BTreeMap::new();
    map.insert(
        "expectedRewriteRecall".into(),
        wilson_metric(
            expected_rewrite
                .iter()
                .filter(|e| predicted_verdict(e) == Some(QualityJudgeVerdict::Rewrite))
                .count(),
            expected_rewrite.len(),
        ),
    );
    map.insert(
        "passFalseRewriteRate".into(),
        wilson_metric(
            expected_pass
                .iter()
                .filter(|e| predicted_verdict(e) == Some(QualityJudgeVerdict::Rewrite))
                .count(),
            expected_pass.len(),
        ),
    );
    map.insert(
        "verdictAgreement".into(),
        wilson_metric(
            known
                .iter()
                .filter(|e| predicted_verdict(e) == e.expected_verdict)
                .count(),
            known.len(),
        ),
    );
    map.insert(
        "invalidRate".into(),
        wilson_metric(
            evaluations
                .iter()
                .filter(|e| e.result.status == QualityJudgeStatus::Invalid)
                .count(),
            evaluations.len(),
        ),
    );
    map.insert(
        "repairExhaustedRate".into(),
        wilson_metric(
            evaluations
                .iter()
                .filter(|e| {
                    e.result.status == QualityJudgeStatus::Invalid && e.result.request_count == 2
                })
                .count(),
            evaluations.len(),
        ),
    );
    map.insert(
        "timeoutRate".into(),
        wilson_metric(
            evaluations
                .iter()
                .filter(|e| e.result.status == QualityJudgeStatus::TimedOut)
                .count(),
            evaluations.len(),
        ),
    );
    map.insert(
        "unavailableRate".into(),
        wilson_metric(
            evaluations
                .iter()
                .filter(|e| e.result.status == QualityJudgeStatus::Unavailable)
                .count(),
            evaluations.len(),
        ),
    );
    let valid_with_expected: Vec<&&QualityBenchmarkEvaluation> = valid
        .iter()
        .copied()
        .filter(|e| e.expected_rule_ids.is_some())
        .collect();
    map.insert(
        "ruleContractRate".into(),
        wilson_metric(
            valid_with_expected
                .iter()
                .filter(|e| {
                    e.expected_rule_ids
                        .as_deref()
                        .is_some_and(|exp| same_string_set(&e.result.rule_ids, exp))
                })
                .count(),
            valid_with_expected.len(),
        ),
    );
    map.insert(
        "evidenceContractRate".into(),
        wilson_metric(valid.len(), evaluations.len()),
    );
    map
}

fn slice_reports(
    evaluations: &[&QualityBenchmarkEvaluation],
    policy: &QualityBenchmarkPolicy,
) -> Vec<Value> {
    let mut reports = Vec::new();
    for dimension in &policy.major_slices {
        let mut buckets: BTreeMap<String, Vec<&QualityBenchmarkEvaluation>> = BTreeMap::new();
        for eval in evaluations {
            let values: Vec<&str> = match dimension.as_str() {
                "rule" => eval
                    .expected_rule_ids
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(String::as_str)
                    .collect(),
                "genre" => vec![eval.slice.genre.as_str()],
                "modelFamily" => vec![eval.slice.model_family.as_str()],
                "lengthBucket" => vec![eval.slice.length_bucket.as_str()],
                "pov" => vec![eval.slice.pov.as_str()],
                "targetType" => vec![eval.slice.target_type.as_str()],
                _ => Vec::new(),
            };
            for val in values {
                if !val.is_empty() {
                    buckets.entry(val.to_owned()).or_default().push(*eval);
                }
            }
        }
        for (value, entries) in buckets {
            reports.push(json!({
                "dimension": dimension,
                "value": value,
                "sampleCount": entries.len(),
                "metrics": metrics_for(&entries),
            }));
        }
    }
    reports
}

fn decision_reasons(
    metrics: &BTreeMap<String, QualityBenchmarkMetric>,
    known_count: usize,
    p95_latency_ms: f64,
    policy: &QualityBenchmarkPolicy,
    stopped: &[String],
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut reasons = Vec::new();
    let mut push = |r: String| {
        if seen.insert(r.clone()) {
            reasons.push(r);
        }
    };
    for s in stopped {
        push(s.clone());
    }
    if known_count == 0 {
        push("no expected labels are available; classification metrics are inconclusive".into());
    }
    for r in threshold_reasons(metrics, policy) {
        push(r);
    }
    if p95_latency_ms > policy.go_no_go.maximum_p95_latency_ms {
        push("p95 latency above threshold".into());
    }
    reasons
}

fn threshold_reasons(
    metrics: &BTreeMap<String, QualityBenchmarkMetric>,
    policy: &QualityBenchmarkPolicy,
) -> Vec<String> {
    let mut reasons = Vec::new();
    if let Some(m) = metrics.get("expectedRewriteRecall")
        && m.denominator > 0
        && m.wilson95_low < policy.go_no_go.minimum_recall
    {
        reasons.push("rewrite recall below threshold".into());
    }
    if let Some(m) = metrics.get("passFalseRewriteRate")
        && m.denominator > 0
        && m.wilson95_high > policy.go_no_go.maximum_false_rewrite_rate
    {
        reasons.push("pass false rewrite rate above threshold".into());
    }
    if let Some(m) = metrics.get("verdictAgreement")
        && m.denominator > 0
        && m.wilson95_low < policy.go_no_go.minimum_agreement
    {
        reasons.push("verdict agreement below threshold".into());
    }
    if let Some(m) = metrics.get("invalidRate")
        && m.wilson95_high > policy.go_no_go.maximum_invalid_rate
    {
        reasons.push("invalid response rate above threshold".into());
    }
    reasons
}

fn early_stop_reason(
    evaluations: &[&QualityBenchmarkEvaluation],
    policy: &QualityBenchmarkPolicy,
) -> Option<&'static str> {
    let minimum = policy.early_stop.minimum_evaluations.unwrap_or(1);
    if evaluations.len() < minimum {
        return None;
    }
    let metrics = metrics_for(evaluations);
    if metrics
        .get("invalidRate")
        .is_some_and(|m| m.denominator > 0 && m.value > policy.early_stop.invalid_rate)
    {
        return Some("early stop: invalid response rate");
    }
    if metrics
        .get("timeoutRate")
        .is_some_and(|m| m.denominator > 0 && m.value > policy.early_stop.timeout_rate)
    {
        return Some("early stop: timeout rate");
    }
    if metrics
        .get("passFalseRewriteRate")
        .is_some_and(|m| m.denominator > 0 && m.value > policy.early_stop.false_rewrite_rate)
    {
        return Some("early stop: pass false rewrite rate");
    }
    None
}

fn budget_reservation_reason(
    evaluations: &[QualityBenchmarkEvaluation],
    pricing: &QualityBenchmarkPricing,
    policy: &QualityBenchmarkPolicy,
) -> Option<&'static str> {
    let used_requests: u128 = evaluations.iter().fold(0u128, |acc, e| {
        acc.saturating_add(e.result.request_count as u128)
    });
    let used_tokens: u128 = evaluations.iter().fold(0u128, |acc, e| {
        acc.saturating_add(e.charge.charged_tokens as u128)
    });
    let used_usd: f64 = evaluations.iter().map(|e| e.charge.charged_usd).sum();
    let max_in = policy.max_input_tokens_per_request as u128;
    let max_out = u128::from(MAX_QUALITY_JUDGE_OUTPUT_TOKENS);
    let reserved_tokens = 2u128.saturating_mul(max_in.saturating_add(max_out));
    let reserved_usd = 2.0
        * ((policy.max_input_tokens_per_request as f64 * pricing.input_usd_per_million_tokens
            + MAX_QUALITY_JUDGE_OUTPUT_TOKENS as f64 * pricing.output_usd_per_million_tokens)
            / 1_000_000.0);
    if used_requests.saturating_add(2) > policy.request_cap as u128 {
        return Some("budget reserved: request cap");
    }
    if used_tokens.saturating_add(reserved_tokens) > policy.token_cap as u128 {
        return Some("budget reserved: token cap");
    }
    if !reserved_usd.is_finite() || used_usd + reserved_usd > policy.cost_cap_usd {
        return Some("budget reserved: cost cap");
    }
    None
}

fn charge_for_result(
    usage: Option<&ResponseUsage>,
    request_count: usize,
    pricing: &QualityBenchmarkPricing,
    policy: &QualityBenchmarkPolicy,
) -> QualityBenchmarkCharge {
    let max_in = policy.max_input_tokens_per_request as u128;
    let max_out = u128::from(MAX_QUALITY_JUDGE_OUTPUT_TOKENS);
    let reserved_tokens_u128 =
        (request_count as u128).saturating_mul(max_in.saturating_add(max_out));
    let reserved_tokens = usize::try_from(reserved_tokens_u128).unwrap_or(usize::MAX);
    let input = usage.and_then(|u| u.input_tokens).filter(|v| v.is_finite());
    let output = usage
        .and_then(|u| u.output_tokens)
        .filter(|v| v.is_finite());
    let reported_total = usage
        .and_then(|u| u.total_tokens.or(u.effective_tokens))
        .filter(|v| v.is_finite());
    let charged_tokens = match reported_total {
        Some(total) => total.max(0.0).round() as usize,
        None => reserved_tokens,
    };
    let charged_usd = match (input, output) {
        (Some(inp), Some(out)) => {
            ((inp.max(0.0) * pricing.input_usd_per_million_tokens)
                + (out.max(0.0) * pricing.output_usd_per_million_tokens))
                / 1_000_000.0
        }
        _ => {
            reserved_tokens_u128 as f64
                * pricing
                    .input_usd_per_million_tokens
                    .max(pricing.output_usd_per_million_tokens)
                / 1_000_000.0
        }
    };
    QualityBenchmarkCharge {
        reserved_tokens,
        charged_tokens,
        charged_usd: round6(charged_usd),
    }
}

fn report_identity(identity: &QualityBenchmarkIdentity<'_>) -> Result<Value, QualityError> {
    let artifacts = &identity.runtime.rule_manifest.artifacts;
    let lang = &identity.runtime.rule_manifest.primary_language;
    let rubric = artifacts.get(&format!("judge-rubric.{lang}.md"));
    let rules = artifacts.get(&format!("judge-rules.{lang}.json"));
    let result_schema = artifacts.get("schemas/judge-result.schema.json");
    let (Some(rubric), Some(rules), Some(result_schema)) = (rubric, rules, result_schema) else {
        return Err(QualityError::new(
            "quality.missing_benchmark_identity",
            "Verified Rule Pack is missing benchmark identity artifacts.",
        ));
    };
    Ok(json!({
        "vesicleCommit": identity.vesicle_commit,
        "harness": {
            "id": identity.runtime.pack_id,
            "version": identity.runtime.pack_version,
            "sourceCommit": identity.runtime.source_commit,
            "manifestSha256": identity.runtime.manifest_sha256,
        },
        "rulePack": {
            "version": identity.runtime.rule_manifest.version,
            "sourceHash": identity.runtime.rule_manifest.source_hash,
        },
        "artifacts": {
            "rubricSha256": rubric,
            "judgeRulesSha256": rules,
            "resultSchemaSha256": result_schema,
        },
        "corpusSha256": identity.corpus_sha256,
    }))
}

fn validate_options(options: &RunQualityBenchmarkOptions<'_>) -> Result<(), QualityError> {
    if !is_kebab_case(options.run_id) {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark runId must be kebab-case.",
        ));
    }
    if options.cases.is_empty() || options.models.is_empty() {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark requires at least one case and model.",
        ));
    }
    let p = options.policy;
    if p.confidence_interval != "wilson-95" {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark confidenceInterval must be wilson-95.",
        ));
    }
    const SUPPORTED_SLICES: [&str; 6] = [
        "rule",
        "genre",
        "modelFamily",
        "lengthBucket",
        "pov",
        "targetType",
    ];
    let mut seen_slices = BTreeSet::new();
    for slice in &p.major_slices {
        if !SUPPORTED_SLICES.contains(&slice.as_str()) || !seen_slices.insert(slice.as_str()) {
            return Err(QualityError::new(
                "quality.invalid_benchmark_plan",
                format!("Benchmark majorSlices entry is invalid or duplicated: {slice}."),
            ));
        }
    }
    if p.repeats_per_case < 1
        || p.minimum_slice_n < 1
        || p.request_cap < 1
        || p.token_cap < 1
        || p.max_input_tokens_per_request < 1
    {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark integer caps must be positive.",
        ));
    }
    if p.max_input_tokens_per_request
        .checked_add(MAX_QUALITY_JUDGE_OUTPUT_TOKENS as usize)
        .and_then(|per_req| per_req.checked_mul(2))
        .is_none()
    {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark maxInputTokensPerRequest exceeds reservation bounds.",
        ));
    }
    if !(1_000..=180_000).contains(&p.judge_timeout_ms) {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark Judge timeout must be an integer from 1000 to 180000 milliseconds.",
        ));
    }
    if !p.cost_cap_usd.is_finite() || p.cost_cap_usd <= 0.0 {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark cost cap must be positive.",
        ));
    }
    for rate in [
        p.go_no_go.minimum_recall,
        p.go_no_go.maximum_false_rewrite_rate,
        p.go_no_go.minimum_agreement,
        p.go_no_go.maximum_invalid_rate,
        p.early_stop.invalid_rate,
        p.early_stop.timeout_rate,
        p.early_stop.false_rewrite_rate,
    ] {
        if !rate.is_finite() || !(0.0..=1.0).contains(&rate) {
            return Err(QualityError::new(
                "quality.invalid_benchmark_plan",
                "Benchmark rates must be between zero and one.",
            ));
        }
    }
    if !p.go_no_go.maximum_p95_latency_ms.is_finite() || p.go_no_go.maximum_p95_latency_ms < 0.0 {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark p95 latency threshold must be non-negative.",
        ));
    }
    if p.early_stop.minimum_evaluations.is_some_and(|m| m < 1) {
        return Err(QualityError::new(
            "quality.invalid_benchmark_plan",
            "Benchmark early-stop minimum evaluations must be a positive integer.",
        ));
    }

    let mut case_ids = BTreeSet::new();
    for item in options.cases {
        if !case_ids.insert(&item.case_id) {
            return Err(QualityError::new(
                "quality.invalid_corpus",
                "Benchmark case ids must be unique.",
            ));
        }
        if item.case_id.is_empty()
            || item.text.is_empty()
            || item.target_type.is_empty()
            || item.genre.is_empty()
            || item.model_family.is_empty()
            || item.length_bucket.is_empty()
            || item.pov.is_empty()
            || !is_sha256_hex(&item.candidate_sha256)
            || sha256_hex(item.text.as_bytes()) != item.candidate_sha256
        {
            return Err(QualityError::new(
                "quality.invalid_corpus",
                format!("Benchmark case {} is invalid.", item.case_id),
            ));
        }
        candidate_type_for_target(&item.target_type)?;
        if (item.expected_verdict == Some(QualityJudgeVerdict::Pass)
            && item
                .expected_rule_ids
                .as_ref()
                .is_some_and(|r| !r.is_empty()))
            || (item.expected_verdict == Some(QualityJudgeVerdict::Rewrite)
                && item.expected_rule_ids.as_ref().is_none_or(Vec::is_empty))
            || (item.expected_verdict.is_none() && item.expected_rule_ids.is_some())
        {
            return Err(QualityError::new(
                "quality.invalid_corpus",
                format!(
                    "Benchmark case {} has inconsistent expected labels.",
                    item.case_id
                ),
            ));
        }
    }

    let mut model_keys = BTreeSet::new();
    for model in &options.models {
        let key = format!(
            "{}\0{}\0{}",
            model.provider_alias, model.protocol, model.model_id
        );
        if !model_keys.insert(key) {
            return Err(QualityError::new(
                "quality.invalid_benchmark_plan",
                "Benchmark models must be unique.",
            ));
        }
        if model.provider_alias.is_empty()
            || model.model_id.is_empty()
            || !model.pricing.input_usd_per_million_tokens.is_finite()
            || !model.pricing.output_usd_per_million_tokens.is_finite()
            || model.pricing.input_usd_per_million_tokens < 0.0
            || model.pricing.output_usd_per_million_tokens < 0.0
        {
            return Err(QualityError::new(
                "quality.invalid_benchmark_plan",
                format!("Benchmark model {} is invalid.", model.model_id),
            ));
        }
    }
    Ok(())
}

fn candidate_type_for_target(target_type: &str) -> Result<QualityCandidateType, QualityError> {
    if target_type == "narrative-prose" {
        Ok(QualityCandidateType::RuntimeProse)
    } else {
        Err(QualityError::new(
            "quality.unsupported_target_type",
            format!(
                "Benchmark targetType {target_type} is not supported by the Runtime Semantic Judge."
            ),
        ))
    }
}

fn benchmark_plan_hash(options: &RunQualityBenchmarkOptions<'_>) -> String {
    let mut cases: Vec<Value> = options
        .cases
        .iter()
        .map(|c| {
            let mut obj = serde_json::Map::new();
            obj.insert("caseId".into(), json!(c.case_id));
            obj.insert("candidateSha256".into(), json!(c.candidate_sha256));
            if let Some(verdict) = c.expected_verdict {
                obj.insert("expectedVerdict".into(), json!(verdict));
            }
            if let Some(rules) = &c.expected_rule_ids {
                obj.insert("expectedRuleIds".into(), json!(rules));
            }
            Value::Object(obj)
        })
        .collect();
    cases.sort_by_key(Value::to_string);
    let mut models: Vec<Value> = options
        .models
        .iter()
        .map(|m| {
            json!({
                "providerAlias": m.provider_alias,
                "protocol": m.protocol,
                "modelId": m.model_id,
                "pricing": m.pricing,
            })
        })
        .collect();
    models.sort_by_key(Value::to_string);
    let payload = json!({
        "version": BENCHMARK_VERSION,
        "runId": options.run_id,
        "corpusSha256": options.identity.corpus_sha256,
        "harness": options.identity.runtime.manifest_sha256,
        "policy": options.policy,
        "cases": cases,
        "models": models,
    });
    sha256_hex(payload.to_string().as_bytes())
}

fn append_evaluation_line(
    path: &Path,
    eval: &QualityBenchmarkEvaluation,
) -> Result<(), QualityError> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| {
            QualityError::new(
                "quality.benchmark_io",
                format!("Cannot open benchmark output: {error}"),
            )
        })?;
    let line = serde_json::to_string(eval).map_err(|error| {
        QualityError::new(
            "quality.serialize_failed",
            format!("Cannot serialize benchmark evaluation: {error}"),
        )
    })?;
    writeln!(file, "{line}").map_err(|error| {
        QualityError::new(
            "quality.benchmark_io",
            format!("Cannot append benchmark evaluation: {error}"),
        )
    })
}

fn wilson_metric(numerator: usize, denominator: usize) -> QualityBenchmarkMetric {
    if denominator == 0 {
        return QualityBenchmarkMetric {
            value: 0.0,
            numerator,
            denominator,
            wilson95_low: 0.0,
            wilson95_high: 0.0,
        };
    }
    let n = denominator as f64;
    let value = numerator as f64 / n;
    let z = 1.959_963_984_540_054_f64;
    let z2 = z * z;
    let factor = 1.0 + z2 / n;
    let center = (value + z2 / (2.0 * n)) / factor;
    let margin = z * ((value * (1.0 - value) + z2 / (4.0 * n)) / n).sqrt() / factor;
    QualityBenchmarkMetric {
        value: round6(value),
        numerator,
        denominator,
        wilson95_low: round6((center - margin).max(0.0)),
        wilson95_high: round6((center + margin).min(1.0)),
    }
}

fn usage_totals(evaluations: &[&QualityBenchmarkEvaluation]) -> (u64, u64, u64) {
    let safe = |v: Option<f64>| {
        v.filter(|x| x.is_finite() && *x >= 0.0)
            .map_or(0u64, |x| x.round() as u64)
    };
    evaluations.iter().fold((0, 0, 0), |(inp, out, tot), item| {
        let u = item.result.usage.as_ref();
        (
            inp + safe(u.and_then(|u| u.input_tokens)),
            out + safe(u.and_then(|u| u.output_tokens)),
            tot + safe(u.and_then(|u| u.total_tokens.or(u.effective_tokens))),
        )
    })
}

fn latency_summary(values: &[f64]) -> (f64, f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let avg = round6(sorted.iter().sum::<f64>() / sorted.len() as f64);
    let p50 = percentile(&sorted, 0.5);
    let p95 = percentile(&sorted, 0.95);
    (avg, p50, p95)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let idx = ((sorted.len() as f64 * p).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    round6(sorted[idx])
}

fn rounded_usage(usage: &ResponseUsage) -> ResponseUsage {
    let round_opt = |v: Option<f64>| v.filter(|x| x.is_finite() && *x >= 0.0).map(f64::round);
    ResponseUsage {
        context_input_tokens: round_opt(usage.context_input_tokens),
        input_tokens: round_opt(usage.input_tokens),
        output_tokens: round_opt(usage.output_tokens),
        total_tokens: round_opt(usage.total_tokens),
        cache_read_input_tokens: round_opt(usage.cache_read_input_tokens),
        cache_write_input_tokens: round_opt(usage.cache_write_input_tokens),
        cache_hit_input_tokens: round_opt(usage.cache_hit_input_tokens),
        cache_miss_input_tokens: round_opt(usage.cache_miss_input_tokens),
        reasoning_tokens: round_opt(usage.reasoning_tokens),
        effective_tokens: round_opt(usage.effective_tokens),
        provider_details: None,
    }
}

fn predicted_verdict(eval: &QualityBenchmarkEvaluation) -> Option<QualityJudgeVerdict> {
    (eval.result.status == QualityJudgeStatus::Valid)
        .then_some(eval.result.verdict)
        .flatten()
}

fn same_string_set(left: &[String], right: &[String]) -> bool {
    let a: BTreeSet<&str> = left.iter().map(String::as_str).collect();
    let b: BTreeSet<&str> = right.iter().map(String::as_str).collect();
    a == b
}

fn model_key(model: &QualityBenchmarkModelRef) -> String {
    format!(
        "{}\0{}\0{}",
        model.provider_alias, model.protocol, model.model_id
    )
}

fn evaluation_key(eval: &QualityBenchmarkEvaluation) -> String {
    evaluation_key_parts(&eval.model, &eval.case_id, eval.repeat)
}

fn evaluation_key_parts(model: &QualityBenchmarkModelRef, case_id: &str, repeat: usize) -> String {
    format!("{}\0{case_id}\0{repeat}", model_key(model))
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn req_str(value: Option<&Value>, label: &str) -> Result<String, QualityError> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            QualityError::new(
                "quality.invalid_corpus",
                format!("{label} must be a non-empty string."),
            )
        })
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
