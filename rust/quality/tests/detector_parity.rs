use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use tempfile::tempdir;
use vesicle_harness::{Layout, verify_pack};
use vesicle_quality::{
    ExperimentalQualityMode, ExperimentalQualitySettingsInput, PolicyActivation, QualityCandidate,
    QualityCandidateType, QualityFinding, QualityFindingSource, QualityJudgeRule,
    QualityJudgeStatus, QualityMaturity, QualityProtectedRange, SemanticRewritePolicyDecision,
    evaluate_quality_candidate, evaluate_semantic_rewrite_policy,
    load_experimental_quality_settings, load_quality_runtime_from_pack, normalize_candidate,
    parse_experimental_quality_settings, parse_judge_rules, parse_semantic_rewrite_policy,
    write_experimental_quality_settings,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn load_repo_runtime() -> vesicle_quality::QualityRuntimeContext {
    let root = repo_root();
    let pack = verify_pack(&root, Layout::Bundled).expect("verify bundled harness pack");
    load_quality_runtime_from_pack(&pack, &root).expect("load anti-ai-flavor quality runtime")
}

#[test]
fn loads_verified_rule_pack_and_matches_detector_calibration_corpus() {
    let runtime = load_repo_runtime();
    assert_eq!(runtime.rules.len(), 14);
    assert_eq!(runtime.judge.as_ref().map(|j| j.rules.len()), Some(23));
    assert!(
        runtime
            .guidance
            .as_deref()
            .is_some_and(|g| !g.trim().is_empty())
    );
    assert!(runtime.semantic_rewrite_policy.is_none());

    let corpus_path = repo_root().join("assets/quality/anti-ai-flavor/calibration/detector.jsonl");
    let source = fs::read_to_string(&corpus_path).expect("read detector.jsonl");
    let mut case_count = 0usize;

    for (line_no, line) in source.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        case_count += 1;
        let case: Value = serde_json::from_str(line).expect("parse detector case");
        let name = case["name"].as_str().unwrap_or("<unnamed>");
        let text = case["text"].as_str().expect("case text");
        let expected: BTreeSet<String> = case["expectedRuleIds"]
            .as_array()
            .expect("expectedRuleIds")
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();

        let eval = evaluate_quality_candidate(
            &QualityCandidate {
                producer: "runtime".into(),
                candidate_type: QualityCandidateType::RuntimeProse,
                content: text.to_owned(),
                protected_ranges: Vec::new(),
            },
            &runtime.rules,
        )
        .expect("evaluate detector case");
        let actual: BTreeSet<String> = eval.findings.iter().map(|f| f.rule_id.clone()).collect();
        assert_eq!(
            actual,
            expected,
            "detector.jsonl line {} ({name}) mismatch",
            line_no + 1
        );
    }
    assert_eq!(case_count, 28);
}

#[test]
fn matches_host_conformance_corpus_including_protected_ranges_and_metrics() {
    let runtime = load_repo_runtime();
    let corpus_path =
        repo_root().join("assets/quality/anti-ai-flavor/calibration/host-conformance.jsonl");
    let source = fs::read_to_string(&corpus_path).expect("read host-conformance.jsonl");
    let mut case_count = 0usize;

    for (line_no, line) in source.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        case_count += 1;
        let case: Value = serde_json::from_str(line).expect("parse host-conformance case");
        let name = case["name"].as_str().unwrap_or("<unnamed>");
        let text = case["text"].as_str().expect("case text");
        let candidate_type: QualityCandidateType =
            serde_json::from_value(case["candidateType"].clone()).expect("candidateType");
        let protected_ranges: Vec<QualityProtectedRange> = case
            .get("protectedRanges")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let expected: BTreeSet<String> = case["expectedRuleIds"]
            .as_array()
            .expect("expectedRuleIds")
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();

        let eval = evaluate_quality_candidate(
            &QualityCandidate {
                producer: "scene-writer".into(),
                candidate_type,
                content: text.to_owned(),
                protected_ranges,
            },
            &runtime.rules,
        )
        .expect("evaluate host-conformance case");
        let actual: BTreeSet<String> = eval.findings.iter().map(|f| f.rule_id.clone()).collect();
        assert_eq!(
            actual,
            expected,
            "host-conformance.jsonl line {} ({name}) mismatch",
            line_no + 1
        );

        if let Some(expected_metrics) = case.get("expectedMetrics").and_then(Value::as_array) {
            for em in expected_metrics {
                let rule_id = em["ruleId"].as_str().unwrap();
                let signal = em["signal"].as_str().unwrap();
                let expected_val = em["value"].as_f64().unwrap();
                let tolerance = em["tolerance"].as_f64().unwrap_or(1e-6);
                let finding = eval
                    .findings
                    .iter()
                    .find(|f| f.rule_id == rule_id)
                    .unwrap_or_else(|| {
                        panic!("missing expected metric finding {rule_id} in {name}")
                    });
                let metric = finding.metric.as_ref().expect("finding metric");
                assert_eq!(metric.signal.as_str(), signal);
                assert!(
                    (metric.value - expected_val).abs() <= tolerance,
                    "metric {signal} in {name}: got {}, expected {} +/- {}",
                    metric.value,
                    expected_val,
                    tolerance
                );
            }
        }
    }
    assert_eq!(case_count, 24);
}

#[test]
fn utf16_offsets_and_nfc_normalization_match_js_with_cjk_and_surrogate_emoji() {
    let runtime = load_repo_runtime();
    // "😀" is 2 UTF-16 code units (4 UTF-8 bytes), "雨" is 1 UTF-16 code unit (3 UTF-8 bytes),
    // "e\u{0301}" normalizes under NFC to "é" (1 UTF-16 code unit).
    let text = "😀雨e\u{0301}\r\n空气中弥漫着铁锈味。";
    assert_eq!(normalize_candidate(text), "😀雨é\n空气中弥漫着铁锈味。");

    let eval = evaluate_quality_candidate(
        &QualityCandidate {
            producer: "runtime".into(),
            candidate_type: QualityCandidateType::RuntimeProse,
            content: text.into(),
            protected_ranges: Vec::new(),
        },
        &runtime.rules,
    )
    .expect("evaluate surrogate/CJK candidate");
    let finding = eval
        .findings
        .iter()
        .find(|f| f.rule_id == "zh-f0-air-thick-with")
        .expect("should match zh-f0-air-thick-with");
    // UTF-16 code units before "空气中弥漫着": "😀"(2) + "雨"(1) + "é"(1) + "\n"(1) = 5.
    assert_eq!(finding.start, 5);
    assert_eq!(finding.end, 11);
    assert_eq!(finding.evidence, "空气中弥漫着");

    // Host-provided protected range in UTF-16 coordinates [5, 11) suppresses the hit.
    let masked = evaluate_quality_candidate(
        &QualityCandidate {
            producer: "runtime".into(),
            candidate_type: QualityCandidateType::RuntimeProse,
            content: text.into(),
            protected_ranges: vec![QualityProtectedRange { start: 5, end: 11 }],
        },
        &runtime.rules,
    )
    .expect("evaluate masked candidate");
    assert!(masked.findings.is_empty());

    // Out-of-bounds protected range fails closed.
    let invalid = evaluate_quality_candidate(
        &QualityCandidate {
            producer: "runtime".into(),
            candidate_type: QualityCandidateType::RuntimeProse,
            content: text.into(),
            protected_ranges: vec![QualityProtectedRange { start: 0, end: 999 }],
        },
        &runtime.rules,
    );
    assert!(invalid.is_err());
}

#[test]
fn quality_yaml_v1_v2_boundaries_and_atomic_roundtrip() {
    // v1 rejects mode: off with retained tuple.
    let err = parse_experimental_quality_settings(
        "version: 1\nmode: off\nproviderAlias: openai\nmodelId: gpt-4o\njudgeTimeoutMs: 15000\n",
        Path::new("quality.yaml"),
    )
    .unwrap_err();
    assert_eq!(err.code, "quality.invalid_settings");

    // v2 allows dormant tuple with mode: off, but rejects partial tuples.
    let dormant = parse_experimental_quality_settings(
        "version: 2\nmode: off\nproviderAlias: \"openai\"\nmodelId: \"gpt-4o\"\njudgeTimeoutMs: 20000\n",
        Path::new("quality.yaml"),
    )
    .expect("v2 dormant tuple");
    assert_eq!(dormant.mode, ExperimentalQualityMode::Off);
    assert_eq!(dormant.provider_alias.as_deref(), Some("openai"));
    assert_eq!(dormant.judge_timeout_ms, Some(20_000));

    let partial = parse_experimental_quality_settings(
        "version: 2\nmode: off\nproviderAlias: openai\n",
        Path::new("quality.yaml"),
    )
    .unwrap_err();
    assert_eq!(partial.code, "quality.incomplete_tuple");

    // Atomic write & reload.
    let dir = tempdir().unwrap();
    let path = dir.path().join("quality.yaml");
    let written = write_experimental_quality_settings(
        &path,
        &ExperimentalQualitySettingsInput {
            mode: ExperimentalQualityMode::Observe,
            provider_alias: Some("openai".into()),
            model_id: Some("judge-model".into()),
            judge_timeout_ms: Some(15_000),
        },
    )
    .expect("write quality.yaml");
    let reloaded = load_experimental_quality_settings(&path).expect("reload quality.yaml");
    assert_eq!(written.identity, reloaded.identity);
    assert_eq!(reloaded.mode, ExperimentalQualityMode::Observe);
}

#[test]
fn semantic_rewrite_policy_parsing_and_pure_eligibility_boundaries() {
    let rules: Vec<QualityJudgeRule> = parse_judge_rules(
        &json!({
            "schema": "judge-rules/v1",
            "module": "anti-ai-flavor",
            "language": "zh-CN",
            "rules": [{
                "id": "zh-f1-pov-leak",
                "title": "POV leak",
                "severity": "tier2",
                "maturity": "stable",
                "targets": ["narrative-prose"],
                "source": "self",
                "evidence": { "mode": "exact-substring", "minCodePoints": 1, "maxCodePoints": 240 }
            }]
        }),
        "anti-ai-flavor",
    )
    .expect("parse judge rules");

    let base_policy = |activation: &str| {
        json!({
            "schema": "quality-semantic-rewrite-policy/v1",
            "module": "anti-ai-flavor",
            "policyVersion": "quality-policy/v2",
            "activation": activation,
            "targetTypes": ["runtime.prose"],
            "blockingRuleIds": ["zh-f1-pov-leak"],
            "minimumConfidenceByRule": { "zh-f1-pov-leak": 0.9 },
            "modelScopes": [{
                "protocol": "openai-chat-compatible",
                "modelFamily": "fixture",
                "modelIds": ["fixture-model"]
            }],
            "onUnknownModel": "observe",
            "onInconclusive": "observe",
            "multiTargetAction": "inconclusive",
            "calibration": {
                "corpusSha256": "a".repeat(64),
                "reportSha256": "b".repeat(64),
                "thresholdVersion": "v1"
            }
        })
    };

    let inactive = parse_semantic_rewrite_policy(&base_policy("inactive"), &rules).unwrap();
    assert_eq!(inactive.activation, PolicyActivation::Inactive);
    let active = parse_semantic_rewrite_policy(&base_policy("active"), &rules).unwrap();

    let finding = |confidence: f64| QualityFinding {
        rule_id: "zh-f1-pov-leak".into(),
        title: "POV leak".into(),
        severity: "tier2".into(),
        maturity: QualityMaturity::Stable,
        start: 0,
        end: 4,
        evidence: "她不知道".into(),
        source: Some(QualityFindingSource::Judge),
        confidence: Some(confidence),
        explanation: None,
        rewrite_instruction: None,
        metric: None,
    };

    assert_eq!(
        evaluate_semantic_rewrite_policy(
            Some(&inactive),
            QualityJudgeStatus::Valid,
            QualityCandidateType::RuntimeProse,
            Some("openai-chat-compatible"),
            Some("fixture-model"),
            &[finding(0.95)],
        )
        .decision,
        SemanticRewritePolicyDecision::Observe
    );
    assert_eq!(
        evaluate_semantic_rewrite_policy(
            Some(&active),
            QualityJudgeStatus::Invalid,
            QualityCandidateType::RuntimeProse,
            Some("openai-chat-compatible"),
            Some("fixture-model"),
            &[finding(0.95)],
        )
        .decision,
        SemanticRewritePolicyDecision::Inconclusive
    );
    assert_eq!(
        evaluate_semantic_rewrite_policy(
            Some(&active),
            QualityJudgeStatus::Valid,
            QualityCandidateType::RuntimeProse,
            Some("openai-chat-compatible"),
            Some("fixture-model"),
            &[finding(0.89)],
        )
        .decision,
        SemanticRewritePolicyDecision::Observe
    );
    assert_eq!(
        evaluate_semantic_rewrite_policy(
            Some(&active),
            QualityJudgeStatus::Valid,
            QualityCandidateType::RuntimeProse,
            Some("openai-chat-compatible"),
            Some("fixture-model"),
            &[finding(0.92)],
        )
        .decision,
        SemanticRewritePolicyDecision::Eligible
    );
}
