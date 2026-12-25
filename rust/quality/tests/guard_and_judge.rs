use std::{
    collections::VecDeque, fs, path::PathBuf, sync::atomic::AtomicBool, thread, time::Duration,
};

use serde_json::json;
use tempfile::tempdir;
use vesicle_agent_loop::provider::{
    ModelRef, ProviderAdapter, ProviderStream, ProviderStreamEvent, ResponseUsage, ToolCall,
    VesicleRequest, VesicleResponse,
};
use vesicle_harness::{Layout, QualityMode, verify_pack};
use vesicle_quality::{
    ExperimentalJudgeConfig, ExperimentalQualityMode, ExperimentalQualityProfileSnapshot,
    LiveTitleOutcome, MAX_QUALITY_ARTIFACT_BYTES, MAX_QUALITY_JUDGE_CODE_UNITS, QualityAction,
    QualityBenchmarkCase, QualityBenchmarkEarlyStop, QualityBenchmarkGoNoGo,
    QualityBenchmarkIdentity, QualityBenchmarkModel, QualityBenchmarkPolicy,
    QualityBenchmarkPricing, QualityCandidateType, QualityDecision, QualityDecisionAction,
    QualityDecisionPhase, QualityDecisionSettlement, QualityJudgeStatus, QualityJudgeVerdict,
    QualityOutcome, QualityRewriteState, QualityTargetKind, QualityTargetWarningReason,
    RunQualityBenchmarkOptions, evaluate_bound_quality, evaluate_bound_quality_targets,
    load_quality_runtime_from_pack, maybe_generate_session_title, observe_bound_quality_with_judge,
    parse_quality_judge_response, pause_for_quality_decision, quality_artifact_target_from_event,
    read_quality_artifact_targets, record_quality_event, record_rejected_quality_round,
    recover_pending_quality, run_quality_benchmark, run_quality_judge, settle_quality_decision,
    upsert_quality_artifact_target, verify_quality_retry_identity,
};
use vesicle_session::{
    SessionStore, SnapshotOptions, load_session_records, load_session_snapshot,
    project_session_history,
    title::{
        project_session_title, project_session_title_generation, project_session_title_usage,
        set_session_title,
    },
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

struct ScriptedProvider {
    responses: VecDeque<Result<VesicleResponse, String>>,
    captured_requests: Vec<(usize, String)>,
    stream_mode: bool,
}

impl ScriptedProvider {
    fn new(responses: Vec<Result<VesicleResponse, String>>) -> Self {
        Self {
            responses: responses.into(),
            captured_requests: Vec::new(),
            stream_mode: false,
        }
    }

    fn streaming(responses: Vec<Result<VesicleResponse, String>>) -> Self {
        Self {
            responses: responses.into(),
            captured_requests: Vec::new(),
            stream_mode: true,
        }
    }
}

impl ProviderAdapter for ScriptedProvider {
    fn complete(&mut self, request: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        self.captured_requests
            .push((request.tools.len(), request.id.to_owned()));
        self.responses
            .pop_front()
            .unwrap_or_else(|| Err("no scripted response".into()))
    }

    fn stream<'a>(&'a mut self, request: &'a VesicleRequest<'_>) -> Option<ProviderStream<'a>> {
        if !self.stream_mode {
            return None;
        }
        self.captured_requests
            .push((request.tools.len(), request.id.to_owned()));
        let next = self
            .responses
            .pop_front()
            .unwrap_or_else(|| Err("no scripted stream response".into()));
        let events: Vec<Result<ProviderStreamEvent, String>> = match next {
            Ok(resp) => vec![
                Ok(ProviderStreamEvent::ContentDelta {
                    delta: "hidden judge delta".into(),
                }),
                Ok(ProviderStreamEvent::Complete {
                    attempt: None,
                    response: Box::new(resp),
                }),
            ],
            Err(e) => vec![Err(e)],
        };
        Some(Box::new(events.into_iter()))
    }
}

fn simple_response(id: &str, content: &str, usage: Option<ResponseUsage>) -> VesicleResponse {
    VesicleResponse {
        id: id.into(),
        content: content.into(),
        reasoning_content: None,
        thinking_blocks: None,
        tool_calls: Vec::new(),
        finish_reason: Some("stop".into()),
        provider_state: None,
        web_search: None,
        usage,
    }
}

#[test]
fn observe_mode_is_advisory_and_never_blocks_ordinary_turns() {
    let runtime = load_repo_runtime();
    let mut state = QualityRewriteState::default();
    let bound = evaluate_bound_quality(
        &runtime,
        "runtime",
        QualityMode::Observe,
        "空气中弥漫着铁锈味。",
        0,
        &mut state,
        None,
    )
    .unwrap()
    .expect("bound evaluation");

    assert_eq!(bound.decision, QualityDecision::Observe);
    assert_eq!(bound.outcome, QualityOutcome::Findings);
    assert_eq!(bound.action, QualityAction::Observe);
    assert_eq!(state.attempts, 0);
}

#[test]
fn rewrite_guard_reads_real_post_image_on_disk_and_recovers_pending_decisions_across_restart() {
    let runtime = load_repo_runtime();
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(dir.path().join("tmp")).unwrap();

    // Scratch tmp/ file must be ignored by quality target extraction.
    let tmp_target = quality_artifact_target_from_event(
        "runtime",
        "call-tmp",
        true,
        Some(&json!({
            "kind": "file_operation",
            "changed": true,
            "operation": "write",
            "path": "tmp/draft.md",
            "bytes": 12,
            "sha256": "a".repeat(64),
        })),
    );
    assert!(tmp_target.is_none());

    // Assistant claims clean text, but actual disk post-image has tier1 slop.
    let artifact_path = workspace.join("chapter1.md");
    let bad_v1 = "空气中弥漫着潮湿的铁锈味。";
    fs::write(&artifact_path, bad_v1).unwrap();

    let target = quality_artifact_target_from_event(
        "runtime",
        "call-1",
        true,
        Some(&json!({
            "kind": "file_operation",
            "changed": true,
            "operation": "write",
            "path": "workspace/chapter1.md",
            "bytes": bad_v1.len(),
            "sha256": "0".repeat(64), // stale hash; guard must re-read real disk bytes
        })),
    )
    .expect("target extracted");

    let mut state = QualityRewriteState::default();
    upsert_quality_artifact_target(&mut state.targets, target);

    let session = SessionStore::create(dir.path(), "guard-session").unwrap();
    session
        .append(json!({ "role": "system", "content": "sys", "metadata": { "engine": "runtime" } }))
        .unwrap();
    session
        .append(json!({ "role": "user", "content": "Write chapter 1" }))
        .unwrap();

    // Round 1: real disk post-image triggers rewrite (attempt 1 of 2).
    let read_1 = read_quality_artifact_targets(dir.path(), &mut state.targets);
    let eval_1 = evaluate_bound_quality_targets(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        &read_1,
        state.attempts,
        &mut state,
        None,
    )
    .unwrap()
    .expect("eval 1");
    assert_eq!(eval_1.decision, QualityDecision::Rewrite);
    assert_eq!(state.attempts, 1);
    record_quality_event(&session, &eval_1).unwrap();
    let resp_1 = simple_response("resp-1", "I wrote clean prose.", None);
    record_rejected_quality_round(&session, &runtime, "runtime", "m", &resp_1, &eval_1, &state)
        .unwrap();

    // Round 2: repeating identical disk post-image immediately exhausts rewrite budget!
    let read_2 = read_quality_artifact_targets(dir.path(), &mut state.targets);
    let eval_2 = evaluate_bound_quality_targets(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        &read_2,
        state.attempts,
        &mut state,
        None,
    )
    .unwrap()
    .expect("eval 2");
    assert_eq!(eval_2.decision, QualityDecision::Exhausted);
    assert_eq!(eval_2.action, QualityAction::AskUser);
    record_quality_event(&session, &eval_2).unwrap();

    let resp_2 = simple_response("resp-2", "I rewrote it cleanly.", None);
    let point = pause_for_quality_decision(
        &session,
        &runtime,
        "runtime",
        &resp_2,
        &eval_2,
        &mut state,
        QualityDecisionPhase::AfterMutations,
        false,
    )
    .unwrap();

    // Simulate process restart: reload durable pending quality decision from disk.
    let recovered = recover_pending_quality(dir.path(), "guard-session").unwrap();
    let recovered_point = recovered
        .decision
        .expect("pendingQualityDecision recovered");
    assert_eq!(recovered_point.warning.id, point.warning.id);
    assert_eq!(recovered_point.request.producer, "runtime");

    // Identity drift check: retry must fail closed if active Harness manifest changed.
    let mut drifted_runtime = runtime.clone();
    drifted_runtime.manifest_sha256 = "f".repeat(64);
    let drift_err = settle_quality_decision(
        dir.path(),
        "guard-session",
        &drifted_runtime,
        "runtime",
        QualityDecisionAction::Retry,
        None,
    )
    .unwrap_err();
    assert_eq!(drift_err.code, "quality.identity_mismatch");

    // Settle via Stop: preserves disk file, clears pending decision, records stopped-by-user.
    let settled = settle_quality_decision(
        dir.path(),
        "guard-session",
        &runtime,
        "runtime",
        QualityDecisionAction::Stop,
        None,
    )
    .unwrap();
    assert!(matches!(settled, QualityDecisionSettlement::Stopped { .. }));
    assert_eq!(fs::read_to_string(&artifact_path).unwrap(), bad_v1);
    let after = recover_pending_quality(dir.path(), "guard-session").unwrap();
    assert!(after.decision.is_none());

    // Now test Accept path on a fresh pending decision.
    let mut state_accept = QualityRewriteState::default();
    let eval_a = evaluate_bound_quality(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        "空气中弥漫着旧味。",
        0,
        &mut state_accept,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(eval_a.decision, QualityDecision::Rewrite);
    let eval_b = evaluate_bound_quality(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        "空气中弥漫着旧味。",
        state_accept.attempts,
        &mut state_accept,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(eval_b.decision, QualityDecision::Exhausted);
    let candidate_resp = simple_response("resp-accept", "空气中弥漫着旧味。", None);
    pause_for_quality_decision(
        &session,
        &runtime,
        "runtime",
        &candidate_resp,
        &eval_b,
        &mut state_accept,
        QualityDecisionPhase::BeforeMutations,
        false,
    )
    .unwrap();
    let accepted = settle_quality_decision(
        dir.path(),
        "guard-session",
        &runtime,
        "runtime",
        QualityDecisionAction::Accept,
        None,
    )
    .unwrap();
    assert!(matches!(
        accepted,
        QualityDecisionSettlement::Accepted { .. }
    ));
    let snapshot =
        load_session_snapshot(dir.path(), "guard-session", SnapshotOptions::default()).unwrap();
    assert!(snapshot.get("pendingQualityDecision").is_none());
    assert!(
        snapshot["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"] == "空气中弥漫着旧味。")
    );

    // Unreadable target (invalid UTF-8) surfaces TargetUnreadable warning, never clean.
    let bin_path = workspace.join("broken.md");
    fs::write(&bin_path, [0xffu8, 0x00, 0xfe]).unwrap();
    let mut broken_targets = vec![
        quality_artifact_target_from_event(
            "runtime",
            "call-bin",
            true,
            Some(&json!({
                "kind": "file_operation",
                "changed": true,
                "operation": "write",
                "path": "workspace/broken.md",
                "bytes": 3,
                "sha256": "a".repeat(64),
            })),
        )
        .unwrap(),
    ];
    let read_broken = read_quality_artifact_targets(dir.path(), &mut broken_targets);
    assert_eq!(
        read_broken[0].warning_reason,
        Some(QualityTargetWarningReason::TargetUnreadable)
    );
}

#[test]
fn semantic_judge_gates_opt_in_confirmation_parses_utf16_rubric_and_repairs_once() {
    let runtime = load_repo_runtime();
    let contract = runtime.judge.as_ref().expect("judge contract");

    // 1. UTF-16 offset parity with surrogate emoji in Judge evidence parsing.
    let candidate = "😀雨敲在铁皮棚上。空气中弥漫着血腥味。";
    let valid_json = json!({
        "schema": "quality-judge-result/v1",
        "verdict": "rewrite",
        "confidence": 0.91,
        "findings": [{
            "ruleId": "zh-f0-air-thick-with",
            "evidence": "空气中弥漫着",
            "confidence": 0.94,
            "explanation": "套话替代身体感受。",
            "rewriteInstruction": "改为直接感官细节。"
        }]
    })
    .to_string();
    let parsed = parse_quality_judge_response(&valid_json, candidate, &contract.rules).unwrap();
    assert_eq!(parsed.verdict, QualityJudgeVerdict::Rewrite);
    // "😀"(2) + "雨敲在铁皮棚上。"(8) = 10 UTF-16 code units.
    assert_eq!(parsed.findings[0].start, 10);
    assert_eq!(parsed.findings[0].end, 16);

    // 2. One bounded repair round on invalid first response + usage aggregation.
    let mut repair_provider = ScriptedProvider::new(vec![
        Ok(simple_response(
            "j1",
            "```json\n{}\n```",
            Some(ResponseUsage {
                input_tokens: Some(10.0),
                output_tokens: Some(2.0),
                ..Default::default()
            }),
        )),
        Ok(simple_response(
            "j2",
            &valid_json,
            Some(ResponseUsage {
                input_tokens: Some(12.0),
                output_tokens: Some(4.0),
                ..Default::default()
            }),
        )),
    ]);
    let res = run_quality_judge(
        &mut repair_provider,
        &vesicle_quality::QualityJudgeRequestOptions {
            provider_id: "openai",
            model: "judge-model",
            contract,
            candidate_type: QualityCandidateType::RuntimeProse,
            target_kind: QualityTargetKind::AssistantResponse,
            content: candidate,
            timeout_ms: Some(15_000),
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        },
    );
    assert_eq!(res.status, QualityJudgeStatus::Valid);
    assert_eq!(res.request_count, 2);
    assert_eq!(res.usage.as_ref().and_then(|u| u.input_tokens), Some(22.0));
    assert!(
        repair_provider
            .captured_requests
            .iter()
            .all(|(tools, _)| *tools == 0)
    );

    // 3. Streaming provider consumes Complete event without exposing deltas.
    let pass_json = json!({
        "schema": "quality-judge-result/v1",
        "verdict": "pass",
        "confidence": 0.99,
        "findings": []
    })
    .to_string();
    let mut stream_provider =
        ScriptedProvider::streaming(vec![Ok(simple_response("js1", &pass_json, None))]);
    let stream_res = run_quality_judge(
        &mut stream_provider,
        &vesicle_quality::QualityJudgeRequestOptions {
            provider_id: "gemini",
            model: "judge-model",
            contract,
            candidate_type: QualityCandidateType::RuntimeProse,
            target_kind: QualityTargetKind::AssistantResponse,
            content: candidate,
            timeout_ms: Some(15_000),
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        },
    );
    assert_eq!(stream_res.status, QualityJudgeStatus::Valid);
    assert_eq!(stream_res.request_count, 1);

    // 4. Oversize candidate refuses before calling provider.
    let mut unused_provider = ScriptedProvider::new(vec![]);
    let big = "a".repeat(MAX_QUALITY_JUDGE_CODE_UNITS + 1);
    let oversize = run_quality_judge(
        &mut unused_provider,
        &vesicle_quality::QualityJudgeRequestOptions {
            provider_id: "openai",
            model: "judge-model",
            contract,
            candidate_type: QualityCandidateType::RuntimeProse,
            target_kind: QualityTargetKind::AssistantResponse,
            content: &big,
            timeout_ms: Some(15_000),
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        },
    );
    assert_eq!(oversize.status, QualityJudgeStatus::Unavailable);
    assert_eq!(oversize.request_count, 0);
    assert!(unused_provider.captured_requests.is_empty());

    // 5. Confirmation gate refuses unconfirmed rewrite and mode=off.
    let mut state = QualityRewriteState::default();
    let mut bound = evaluate_bound_quality(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        "她把伞收起来，雨水顺着台阶往下淌。",
        0,
        &mut state,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(bound.decision, QualityDecision::Pass);

    let unconfirmed = ExperimentalJudgeConfig {
        mode: ExperimentalQualityMode::Rewrite,
        rewrite_confirmed: false,
        provider_id: "openai".into(),
        model_id: "judge-model".into(),
        protocol: "openai-chat-compatible".into(),
        judge_timeout_ms: 15_000,
        config_identity: "a".repeat(64),
        temperature_supported: true,
        reasoning_tier_supported: false,
    };
    let err = observe_bound_quality_with_judge(
        &mut bound,
        &runtime,
        &unconfirmed,
        &mut unused_provider,
        &mut state,
    )
    .unwrap_err();
    assert_eq!(err.code, "quality.judge_confirmation_required");

    // 6. Confirmed rewrite promotes Judge findings into blocking rewrite.
    let confirmed = ExperimentalJudgeConfig {
        rewrite_confirmed: true,
        ..unconfirmed
    };
    let judge_hit_json = json!({
        "schema": "quality-judge-result/v1",
        "verdict": "rewrite",
        "confidence": 0.93,
        "findings": [{
            "ruleId": "zh-f1-scenery-not-sensation",
            "evidence": "雨水顺着台阶往下淌",
            "confidence": 0.93,
            "explanation": "只写画面。",
            "rewriteInstruction": "补充身体触感。"
        }]
    })
    .to_string();
    let mut hit_provider =
        ScriptedProvider::new(vec![Ok(simple_response("j3", &judge_hit_json, None))]);
    observe_bound_quality_with_judge(
        &mut bound,
        &runtime,
        &confirmed,
        &mut hit_provider,
        &mut state,
    )
    .unwrap();
    assert_eq!(bound.decision, QualityDecision::Rewrite);
    assert_eq!(bound.action, QualityAction::Rewrite);
    assert_eq!(state.attempts, 1);
}

#[test]
fn benchmark_runner_requires_authorization_enforces_caps_and_resumes_append_only() {
    let runtime = load_repo_runtime();
    let dir = tempdir().unwrap();
    let output_path = dir.path().join("events.jsonl");

    let text1 = "她关上走廊的灯，把手擦干。";
    let text2 = "门轴发出轻响，他退后半步。";
    let sha = |s: &str| {
        use sha2::{Digest, Sha256};
        Sha256::digest(s.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let cases = vec![
        QualityBenchmarkCase {
            case_id: "case-1".into(),
            text: text1.into(),
            candidate_sha256: sha(text1),
            target_type: "narrative-prose".into(),
            genre: "mystery".into(),
            model_family: "fixture".into(),
            length_bucket: "short".into(),
            pov: "third".into(),
            expected_verdict: Some(QualityJudgeVerdict::Pass),
            expected_rule_ids: Some(Vec::new()),
        },
        QualityBenchmarkCase {
            case_id: "case-2".into(),
            text: text2.into(),
            candidate_sha256: sha(text2),
            target_type: "narrative-prose".into(),
            genre: "mystery".into(),
            model_family: "fixture".into(),
            length_bucket: "short".into(),
            pov: "third".into(),
            expected_verdict: Some(QualityJudgeVerdict::Pass),
            expected_rule_ids: Some(Vec::new()),
        },
    ];
    let policy = QualityBenchmarkPolicy {
        repeats_per_case: 1,
        confidence_interval: "wilson-95".into(),
        major_slices: vec!["genre".into()],
        minimum_slice_n: 1,
        request_cap: 3, // allows 1 evaluation (reserves 2), blocks 2nd evaluation (used 1 + 2 = 3 <= 3 -> runs 2nd? wait: 1+2=3 fits! Use cap=2 to stop after 1st!)
        token_cap: 1_000_000,
        cost_cap_usd: 10.0,
        max_input_tokens_per_request: 2_000,
        judge_timeout_ms: 15_000,
        minimum_interval_ms: 0,
        go_no_go: QualityBenchmarkGoNoGo {
            minimum_recall: 0.9,
            maximum_false_rewrite_rate: 0.05,
            minimum_agreement: 0.9,
            maximum_invalid_rate: 0.05,
            maximum_p95_latency_ms: 15_000.0,
        },
        early_stop: QualityBenchmarkEarlyStop {
            minimum_evaluations: Some(10),
            invalid_rate: 0.5,
            timeout_rate: 0.5,
            false_rewrite_rate: 0.5,
        },
    };
    let mut capped_policy = policy.clone();
    capped_policy.request_cap = 2; // 1st eval reserves 2 <= 2 (uses 1); 2nd eval checks 1 + 2 = 3 > 2 -> stops!

    // Refuses without allow_live.
    let mut provider_refused = ScriptedProvider::new(vec![]);
    let err = run_quality_benchmark(RunQualityBenchmarkOptions {
        allow_live: false,
        run_id: "pilot-1",
        output_path: &output_path,
        cases: &cases,
        models: vec![QualityBenchmarkModel {
            provider_alias: "openai".into(),
            protocol: "openai-chat-completions".into(),
            model_id: "judge-model".into(),
            provider: &mut provider_refused,
            pricing: QualityBenchmarkPricing {
                input_usd_per_million_tokens: 1.0,
                output_usd_per_million_tokens: 2.0,
            },
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        }],
        identity: QualityBenchmarkIdentity {
            vesicle_commit: &"c".repeat(40),
            corpus_sha256: &"d".repeat(64),
            runtime: &runtime,
        },
        policy: &capped_policy,
    })
    .unwrap_err();
    assert_eq!(err.code, "quality.benchmark_authorization_required");
    assert!(provider_refused.captured_requests.is_empty());

    // Runs with allow_live: true and stops before exceeding request_cap=2.
    let pass_json = json!({
        "schema": "quality-judge-result/v1",
        "verdict": "pass",
        "confidence": 0.95,
        "findings": []
    })
    .to_string();
    let mut provider = ScriptedProvider::new(vec![
        Ok(simple_response("b1", &pass_json, None)),
        Ok(simple_response("b2", &pass_json, None)),
    ]);
    let res = run_quality_benchmark(RunQualityBenchmarkOptions {
        allow_live: true,
        run_id: "pilot-1",
        output_path: &output_path,
        cases: &cases,
        models: vec![QualityBenchmarkModel {
            provider_alias: "openai".into(),
            protocol: "openai-chat-completions".into(),
            model_id: "judge-model".into(),
            provider: &mut provider,
            pricing: QualityBenchmarkPricing {
                input_usd_per_million_tokens: 1.0,
                output_usd_per_million_tokens: 2.0,
            },
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        }],
        identity: QualityBenchmarkIdentity {
            vesicle_commit: &"c".repeat(40),
            corpus_sha256: &"d".repeat(64),
            runtime: &runtime,
        },
        policy: &capped_policy,
    })
    .unwrap();
    assert_eq!(res.evaluations.len(), 1);
    assert_eq!(res.stopped_early.len(), 1);
    assert_eq!(res.stopped_early[0].reason, "budget reserved: request cap");
    assert_eq!(res.report["privacy"]["containsCandidateText"], false);
    assert_eq!(res.report["privacy"]["containsRawResponses"], false);
    let logged = fs::read_to_string(&output_path).unwrap();
    assert!(!logged.contains(text1));
}

#[test]
fn live_title_generation_claims_completes_honors_manual_precedence_and_cooldown() {
    let dir = tempdir().unwrap();
    let session = SessionStore::create(dir.path(), "title-live").unwrap();
    session
        .append(json!({ "role": "system", "content": "sys" }))
        .unwrap();
    let user = session
        .append(json!({ "role": "user", "content": "Design the Stage narrative bootstrap" }))
        .unwrap();
    let assistant = session
        .append(
            json!({ "role": "assistant", "content": "Froze Module A and Module B with SHA-256." }),
        )
        .unwrap();

    let model = ModelRef {
        provider: "openai".into(),
        model: "title-model".into(),
    };

    // 1. Retryable failure records cooldown without corrupting provider history.
    let mut failing = ScriptedProvider::new(vec![Err("503 service unavailable".into())]);
    let t0 = 1_700_000_000_000i64;
    let failed = maybe_generate_session_title(
        dir.path(),
        "title-live",
        &mut failing,
        &model,
        t0,
        true,
        None,
    )
    .unwrap();
    assert_eq!(
        failed,
        LiveTitleOutcome::RecordedFailure {
            failure_class: "service".into(),
            retryable: true,
        }
    );

    // 2. Within 5-minute cooldown, claim is skipped (0 provider calls).
    let mut skipped_provider = ScriptedProvider::new(vec![]);
    let during_cooldown = maybe_generate_session_title(
        dir.path(),
        "title-live",
        &mut skipped_provider,
        &model,
        t0 + 60_000,
        true,
        None,
    )
    .unwrap();
    assert_eq!(during_cooldown, LiveTitleOutcome::Skipped);
    assert!(skipped_provider.captured_requests.is_empty());

    // 3. After cooldown expires (note complete_title_generation stamps wall-clock now),
    // use a far-future timestamp to advance past cooldown and generate a sanitized title.
    let future_ms = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .timestamp_millis()
        + 10 * 60_000;
    let mut succeeding = ScriptedProvider::new(vec![Ok(simple_response(
        "t1",
        "  \"Stage Bootstrap\nDesign\"\u{0007}  ",
        Some(ResponseUsage {
            input_tokens: Some(18.0),
            output_tokens: Some(5.0),
            ..Default::default()
        }),
    ))]);
    let published = maybe_generate_session_title(
        dir.path(),
        "title-live",
        &mut succeeding,
        &model,
        future_ms,
        true,
        None,
    )
    .unwrap();
    assert_eq!(
        published,
        LiveTitleOutcome::Published {
            title: "Stage BootstrapDesign".into()
        }
    );
    assert!(
        succeeding
            .captured_requests
            .iter()
            .all(|(tools, _)| *tools == 0)
    );

    let records = load_session_records(dir.path(), "title-live").unwrap();
    let title = project_session_title(&records).expect("projected title");
    assert_eq!(title["source"], "generated");
    assert_eq!(title["firstUserUuid"], user["uuid"]);
    assert_eq!(title["firstAssistantUuid"], assistant["uuid"]);
    let gen_state = project_session_title_generation(&records);
    assert_eq!(gen_state.settled, Some(true));
    assert_eq!(project_session_title_usage(&records).len(), 1);

    // Provider history excludes all title metadata records.
    let history = project_session_history(&records).unwrap();
    assert_eq!(history.len(), 2);

    // 4. Manual title always wins and refuses subsequent generation claims.
    let session2 = SessionStore::create(dir.path(), "title-manual").unwrap();
    session2
        .append(json!({ "role": "system", "content": "sys" }))
        .unwrap();
    session2
        .append(json!({ "role": "user", "content": "Hello" }))
        .unwrap();
    session2
        .append(json!({ "role": "assistant", "content": "Hi" }))
        .unwrap();
    set_session_title(dir.path(), "title-manual", "Author Chosen Title").unwrap();

    let mut unused = ScriptedProvider::new(vec![]);
    let outcome = maybe_generate_session_title(
        dir.path(),
        "title-manual",
        &mut unused,
        &model,
        future_ms,
        true,
        None,
    )
    .unwrap();
    assert_eq!(outcome, LiveTitleOutcome::Skipped);
    assert!(unused.captured_requests.is_empty());
    let recs2 = load_session_records(dir.path(), "title-manual").unwrap();
    assert_eq!(
        project_session_title(&recs2).unwrap()["title"],
        "Author Chosen Title"
    );
    assert_eq!(project_session_title(&recs2).unwrap()["source"], "user");

    // 5. "connection aborted" transport error is classified as retryable network failure,
    // NOT cancelled; explicit cancellation flag returns LiveTitleOutcome::Cancelled.
    let session3 = SessionStore::create(dir.path(), "title-abort-vs-cancel").unwrap();
    session3
        .append(json!({ "role": "system", "content": "sys" }))
        .unwrap();
    session3
        .append(json!({ "role": "user", "content": "Check transport error" }))
        .unwrap();
    session3
        .append(json!({ "role": "assistant", "content": "Checked." }))
        .unwrap();
    let mut aborted_transport =
        ScriptedProvider::new(vec![Err("connection aborted by peer".into())]);
    let transport_outcome = maybe_generate_session_title(
        dir.path(),
        "title-abort-vs-cancel",
        &mut aborted_transport,
        &model,
        t0,
        true,
        None,
    )
    .unwrap();
    assert_eq!(
        transport_outcome,
        LiveTitleOutcome::RecordedFailure {
            failure_class: "network".into(),
            retryable: true,
        }
    );

    let session4 = SessionStore::create(dir.path(), "title-explicit-cancel").unwrap();
    session4
        .append(json!({ "role": "system", "content": "sys" }))
        .unwrap();
    session4
        .append(json!({ "role": "user", "content": "Cancel me" }))
        .unwrap();
    session4
        .append(json!({ "role": "assistant", "content": "Done." }))
        .unwrap();
    let cancel_flag = AtomicBool::new(true);
    let mut unused2 = ScriptedProvider::new(vec![]);
    let cancel_outcome = maybe_generate_session_title(
        dir.path(),
        "title-explicit-cancel",
        &mut unused2,
        &model,
        t0,
        true,
        Some(&cancel_flag),
    )
    .unwrap();
    assert_eq!(cancel_outcome, LiveTitleOutcome::Cancelled);
    assert!(unused2.captured_requests.is_empty());
}

#[test]
fn oversize_artifact_streams_full_sha256_validates_utf8_and_rejects_symlinks() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    // Oversize valid UTF-8 (multi-byte CJK crossing 64 KiB chunk boundaries and > 1 MiB).
    let unit = "雨落站台。"; // 15 UTF-8 bytes
    let valid_oversize = unit.repeat((MAX_QUALITY_ARTIFACT_BYTES / unit.len()) + 500);
    assert!(valid_oversize.len() > MAX_QUALITY_ARTIFACT_BYTES);
    let valid_path = workspace.join("big_valid.md");
    fs::write(&valid_path, &valid_oversize).unwrap();
    let expected_full_sha: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(valid_oversize.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };

    let mut targets = vec![
        quality_artifact_target_from_event(
            "runtime",
            "c1",
            true,
            Some(&json!({
                "kind": "file_operation",
                "changed": true,
                "operation": "write",
                "path": "workspace/big_valid.md",
                "bytes": valid_oversize.len(),
                "sha256": "0".repeat(64),
            })),
        )
        .unwrap(),
    ];
    let results = read_quality_artifact_targets(dir.path(), &mut targets);
    assert_eq!(
        results[0].warning_reason,
        Some(QualityTargetWarningReason::TargetOversize)
    );
    assert_eq!(results[0].target.bytes, valid_oversize.len());
    assert_eq!(results[0].target.post_image_hash, expected_full_sha);

    // Oversize file whose invalid UTF-8 bytes occur AFTER the 1 MiB boundary must be TargetUnreadable.
    let mut bad_bytes = vec![b'a'; MAX_QUALITY_ARTIFACT_BYTES + 1024];
    bad_bytes.extend_from_slice(&[0xff, 0xfe]);
    fs::write(workspace.join("big_invalid.md"), &bad_bytes).unwrap();
    let mut bad_targets = vec![
        quality_artifact_target_from_event(
            "runtime",
            "c2",
            true,
            Some(&json!({
                "kind": "file_operation",
                "changed": true,
                "operation": "write",
                "path": "workspace/big_invalid.md",
                "bytes": bad_bytes.len(),
                "sha256": "0".repeat(64),
            })),
        )
        .unwrap(),
    ];
    let bad_results = read_quality_artifact_targets(dir.path(), &mut bad_targets);
    assert_eq!(
        bad_results[0].warning_reason,
        Some(QualityTargetWarningReason::TargetUnreadable)
    );

    #[cfg(unix)]
    {
        let secret = dir.path().join("outside.txt");
        fs::write(&secret, "outside").unwrap();
        std::os::unix::fs::symlink(&secret, workspace.join("linked.md")).unwrap();
        let mut link_targets = vec![
            quality_artifact_target_from_event(
                "runtime",
                "c3",
                true,
                Some(&json!({
                    "kind": "file_operation",
                    "changed": true,
                    "operation": "write",
                    "path": "workspace/linked.md",
                    "bytes": 7,
                    "sha256": "a".repeat(64),
                })),
            )
            .unwrap(),
        ];
        let link_results = read_quality_artifact_targets(dir.path(), &mut link_targets);
        assert_eq!(
            link_results[0].warning_reason,
            Some(QualityTargetWarningReason::TargetUnreadable)
        );
    }
}

#[test]
fn retry_settlement_avoids_duplicate_tool_calls_verifies_all_judge_fields_and_settles_interrupted_rewrite()
 {
    let runtime = load_repo_runtime();
    let dir = tempdir().unwrap();
    let session = SessionStore::create(dir.path(), "retry-settlement").unwrap();
    session
        .append(json!({ "role": "system", "content": "sys", "metadata": { "engine": "runtime" } }))
        .unwrap();
    session
        .append(json!({ "role": "user", "content": "Draft scene" }))
        .unwrap();

    let judge_snap = ExperimentalQualityProfileSnapshot {
        mode: "rewrite".into(),
        provider_id: "openai".into(),
        model_id: "judge-a".into(),
        protocol: "openai-chat-compatible".into(),
        judge_timeout_ms: 15_000,
        config_identity: "a".repeat(64),
    };

    // 1. Retry with tool calls when assistant tool call was already durably recorded must not duplicate it.
    let mut state = QualityRewriteState {
        experimental_judge: Some(judge_snap.clone()),
        ..Default::default()
    };
    let e1 = evaluate_bound_quality(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        "空气中弥漫着雾气。",
        0,
        &mut state,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(e1.decision, QualityDecision::Rewrite);
    let e2 = evaluate_bound_quality(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        "空气中弥漫着雾气。",
        state.attempts,
        &mut state,
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(e2.decision, QualityDecision::Exhausted);

    let call = ToolCall {
        id: "call_existing_1".into(),
        name: "write_file".into(),
        arguments: "{\"path\":\"workspace/a.md\",\"content\":\"x\"}".into(),
    };
    // Pre-record the assistant tool call in session history (simulating crash recovery).
    session
        .append(json!({
            "role": "assistant",
            "content": "",
            "metadata": { "toolCalls": [call] }
        }))
        .unwrap();
    let resp = VesicleResponse {
        id: "resp-tool".into(),
        content: "空气中弥漫着雾气。".into(),
        reasoning_content: None,
        thinking_blocks: None,
        tool_calls: vec![call.clone()],
        finish_reason: Some("tool_calls".into()),
        provider_state: None,
        web_search: None,
        usage: None,
    };
    let point = pause_for_quality_decision(
        &session,
        &runtime,
        "runtime",
        &resp,
        &e2,
        &mut state,
        QualityDecisionPhase::BeforeMutations,
        false,
    )
    .unwrap();

    // Changing any of the 6 ExperimentalQualityProfileSnapshot fields refuses retry!
    let mut changed_timeout = judge_snap.clone();
    changed_timeout.judge_timeout_ms = 30_000;
    assert_eq!(
        verify_quality_retry_identity(
            &runtime,
            "runtime",
            &point.quality_state,
            Some(&changed_timeout)
        )
        .unwrap_err()
        .code,
        "quality.judge_identity_mismatch"
    );

    // Matching all 6 fields authorizes retry and does not duplicate `call_existing_1`.
    let retried = settle_quality_decision(
        dir.path(),
        "retry-settlement",
        &runtime,
        "runtime",
        QualityDecisionAction::Retry,
        Some(&judge_snap),
    )
    .unwrap();
    assert!(matches!(
        retried,
        QualityDecisionSettlement::RetryAuthorized { .. }
    ));
    let records = load_session_records(dir.path(), "retry-settlement").unwrap();
    let assistant_call_occurrences = records
        .iter()
        .filter(|r| r["role"] == "assistant")
        .filter(|r| {
            r["metadata"]["toolCalls"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|c| c["id"] == "call_existing_1"))
        })
        .count();
    assert_eq!(assistant_call_occurrences, 1);

    // 2. Interrupted pendingQualityRewrite (without pendingQualityDecision) settles cleanly via Stop/Accept/Retry.
    let session2 = SessionStore::create(dir.path(), "interrupted-rewrite").unwrap();
    session2
        .append(json!({ "role": "system", "content": "sys", "metadata": { "engine": "runtime" } }))
        .unwrap();
    let mut s2_state = QualityRewriteState::default();
    let ev = evaluate_bound_quality(
        &runtime,
        "runtime",
        QualityMode::Rewrite,
        "空气中弥漫着尘埃。",
        0,
        &mut s2_state,
        None,
    )
    .unwrap()
    .unwrap();
    record_quality_event(&session2, &ev).unwrap();
    let r_cand = simple_response("resp-int", "空气中弥漫着尘埃。", None);
    record_rejected_quality_round(&session2, &runtime, "runtime", "m", &r_cand, &ev, &s2_state)
        .unwrap();

    let rec = recover_pending_quality(dir.path(), "interrupted-rewrite").unwrap();
    assert!(rec.decision.is_none());
    assert!(rec.rewrite.is_some());

    let retry_int = settle_quality_decision(
        dir.path(),
        "interrupted-rewrite",
        &runtime,
        "runtime",
        QualityDecisionAction::Retry,
        None,
    )
    .unwrap();
    assert!(matches!(
        retry_int,
        QualityDecisionSettlement::RetryAuthorized { .. }
    ));

    let accepted_int = settle_quality_decision(
        dir.path(),
        "interrupted-rewrite",
        &runtime,
        "runtime",
        QualityDecisionAction::Accept,
        None,
    )
    .unwrap();
    assert!(matches!(
        accepted_int,
        QualityDecisionSettlement::Accepted { .. }
    ));
    let after_int = recover_pending_quality(dir.path(), "interrupted-rewrite").unwrap();
    assert!(after_int.decision.is_none());
    assert!(after_int.rewrite.is_none());
}

#[test]
fn judge_rejects_tool_calls_exhausts_repair_and_enforces_pre_repair_deadline() {
    let runtime = load_repo_runtime();
    let contract = runtime.judge.as_ref().expect("judge contract");
    let candidate = "雨水敲在铁皮棚上。";

    // 1. Judge returning a tool call is rejected; if repair also fails, returns Invalid.
    let mut tool_resp = simple_response(
        "jt1",
        "{\"schema\":\"quality-judge-result/v1\",\"verdict\":\"pass\",\"confidence\":0.9,\"findings\":[]}",
        None,
    );
    tool_resp.tool_calls.push(ToolCall {
        id: "bad-call".into(),
        name: "read_file".into(),
        arguments: "{}".into(),
    });
    let mut bad_provider = ScriptedProvider::new(vec![
        Ok(tool_resp),
        Ok(simple_response("jt2", "still-not-json", None)),
    ]);
    let res = run_quality_judge(
        &mut bad_provider,
        &vesicle_quality::QualityJudgeRequestOptions {
            provider_id: "openai",
            model: "judge-model",
            contract,
            candidate_type: QualityCandidateType::RuntimeProse,
            target_kind: QualityTargetKind::AssistantResponse,
            content: candidate,
            timeout_ms: Some(15_000),
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        },
    );
    assert_eq!(res.status, QualityJudgeStatus::Invalid);
    assert_eq!(res.request_count, 2);

    // 2. When attempt 1 exhausts timeout_ms, format-repair round is skipped and status is TimedOut.
    struct SlowMalformedProvider;
    impl ProviderAdapter for SlowMalformedProvider {
        fn complete(&mut self, _request: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
            thread::sleep(Duration::from_millis(25));
            Ok(simple_response("slow1", "malformed", None))
        }
    }
    let mut slow = SlowMalformedProvider;
    let timed_out = run_quality_judge(
        &mut slow,
        &vesicle_quality::QualityJudgeRequestOptions {
            provider_id: "openai",
            model: "judge-model",
            contract,
            candidate_type: QualityCandidateType::RuntimeProse,
            target_kind: QualityTargetKind::AssistantResponse,
            content: candidate,
            timeout_ms: Some(10),
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        },
    );
    assert_eq!(timed_out.status, QualityJudgeStatus::TimedOut);
    assert_eq!(timed_out.request_count, 1);
}

#[test]
fn benchmark_resumes_skips_completed_rejects_plan_mismatch_and_enforces_token_and_cost_caps() {
    let runtime = load_repo_runtime();
    let dir = tempdir().unwrap();
    let output_path = dir.path().join("resume.jsonl");
    let sha = |s: &str| {
        use sha2::{Digest, Sha256};
        Sha256::digest(s.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let text1 = "她关上走廊的灯，把手擦干。";
    let text2 = "门轴发出轻响，他退后半步。";
    let cases = vec![
        QualityBenchmarkCase {
            case_id: "c1".into(),
            text: text1.into(),
            candidate_sha256: sha(text1),
            target_type: "narrative-prose".into(),
            genre: "noir".into(),
            model_family: "fixture".into(),
            length_bucket: "short".into(),
            pov: "third".into(),
            expected_verdict: None,
            expected_rule_ids: None,
        },
        QualityBenchmarkCase {
            case_id: "c2".into(),
            text: text2.into(),
            candidate_sha256: sha(text2),
            target_type: "narrative-prose".into(),
            genre: "noir".into(),
            model_family: "fixture".into(),
            length_bucket: "short".into(),
            pov: "third".into(),
            expected_verdict: None,
            expected_rule_ids: None,
        },
    ];
    let pass_json = json!({
        "schema": "quality-judge-result/v1",
        "verdict": "pass",
        "confidence": 0.95,
        "findings": []
    })
    .to_string();

    let base_policy = QualityBenchmarkPolicy {
        repeats_per_case: 1,
        confidence_interval: "wilson-95".into(),
        major_slices: vec!["genre".into()],
        minimum_slice_n: 1,
        request_cap: 10,
        token_cap: 1_000_000,
        cost_cap_usd: 10.0,
        max_input_tokens_per_request: 1_000,
        judge_timeout_ms: 15_000,
        minimum_interval_ms: 0,
        go_no_go: QualityBenchmarkGoNoGo {
            minimum_recall: 0.9,
            maximum_false_rewrite_rate: 0.05,
            minimum_agreement: 0.9,
            maximum_invalid_rate: 0.05,
            maximum_p95_latency_ms: 15_000.0,
        },
        early_stop: QualityBenchmarkEarlyStop {
            minimum_evaluations: Some(10),
            invalid_rate: 0.5,
            timeout_rate: 0.5,
            false_rewrite_rate: 0.5,
        },
    };

    // Run 1: stop after case 1 by having provider succeed on c1 and fail? Better: run with 1-eval output,
    // then resume with full cases! Actually run with both cases where provider completes c1 & c2,
    // then resume on the exact same output -> 0 new provider calls!
    let mut p1 = ScriptedProvider::new(vec![
        Ok(simple_response("r1", &pass_json, None)),
        Ok(simple_response("r2", &pass_json, None)),
    ]);
    let r1 = run_quality_benchmark(RunQualityBenchmarkOptions {
        allow_live: true,
        run_id: "resume-pilot",
        output_path: &output_path,
        cases: &cases,
        models: vec![QualityBenchmarkModel {
            provider_alias: "openai".into(),
            protocol: "openai-chat-completions".into(),
            model_id: "judge-model".into(),
            provider: &mut p1,
            pricing: QualityBenchmarkPricing {
                input_usd_per_million_tokens: 1.0,
                output_usd_per_million_tokens: 2.0,
            },
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        }],
        identity: QualityBenchmarkIdentity {
            vesicle_commit: &"c".repeat(40),
            corpus_sha256: &"d".repeat(64),
            runtime: &runtime,
        },
        policy: &base_policy,
    })
    .unwrap();
    assert_eq!(r1.evaluations.len(), 2);

    // Resumed run with identical plan skips all completed rows (0 provider calls).
    let mut p2 = ScriptedProvider::new(vec![]);
    let r2 = run_quality_benchmark(RunQualityBenchmarkOptions {
        allow_live: true,
        run_id: "resume-pilot",
        output_path: &output_path,
        cases: &cases,
        models: vec![QualityBenchmarkModel {
            provider_alias: "openai".into(),
            protocol: "openai-chat-completions".into(),
            model_id: "judge-model".into(),
            provider: &mut p2,
            pricing: QualityBenchmarkPricing {
                input_usd_per_million_tokens: 1.0,
                output_usd_per_million_tokens: 2.0,
            },
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        }],
        identity: QualityBenchmarkIdentity {
            vesicle_commit: &"c".repeat(40),
            corpus_sha256: &"d".repeat(64),
            runtime: &runtime,
        },
        policy: &base_policy,
    })
    .unwrap();
    assert_eq!(r2.evaluations.len(), 2);
    assert!(p2.captured_requests.is_empty());

    // Mismatched plan hash on the same output path is rejected.
    let mut changed_policy = base_policy.clone();
    changed_policy.request_cap = 20;
    let mut p3 = ScriptedProvider::new(vec![]);
    let mismatch = run_quality_benchmark(RunQualityBenchmarkOptions {
        allow_live: true,
        run_id: "resume-pilot",
        output_path: &output_path,
        cases: &cases,
        models: vec![QualityBenchmarkModel {
            provider_alias: "openai".into(),
            protocol: "openai-chat-completions".into(),
            model_id: "judge-model".into(),
            provider: &mut p3,
            pricing: QualityBenchmarkPricing {
                input_usd_per_million_tokens: 1.0,
                output_usd_per_million_tokens: 2.0,
            },
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        }],
        identity: QualityBenchmarkIdentity {
            vesicle_commit: &"c".repeat(40),
            corpus_sha256: &"d".repeat(64),
            runtime: &runtime,
        },
        policy: &changed_policy,
    })
    .unwrap_err();
    assert_eq!(mismatch.code, "quality.benchmark_plan_mismatch");

    // Token cap reservation stops before calling provider when 2 * (max_in + 2048) > token_cap.
    let mut token_capped = base_policy.clone();
    token_capped.token_cap = 5_000; // 2 * (1000 + 2048) = 6096 > 5000
    let mut p_tok = ScriptedProvider::new(vec![]);
    let tok_res = run_quality_benchmark(RunQualityBenchmarkOptions {
        allow_live: true,
        run_id: "token-cap-pilot",
        output_path: &dir.path().join("tok.jsonl"),
        cases: &cases,
        models: vec![QualityBenchmarkModel {
            provider_alias: "openai".into(),
            protocol: "openai-chat-completions".into(),
            model_id: "judge-model".into(),
            provider: &mut p_tok,
            pricing: QualityBenchmarkPricing {
                input_usd_per_million_tokens: 1.0,
                output_usd_per_million_tokens: 2.0,
            },
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        }],
        identity: QualityBenchmarkIdentity {
            vesicle_commit: &"c".repeat(40),
            corpus_sha256: &"d".repeat(64),
            runtime: &runtime,
        },
        policy: &token_capped,
    })
    .unwrap();
    assert!(tok_res.evaluations.is_empty());
    assert_eq!(
        tok_res.stopped_early[0].reason,
        "budget reserved: token cap"
    );

    // Cost cap reservation stops before calling provider when 2-request reserved USD > cost_cap_usd.
    let mut cost_capped = base_policy.clone();
    cost_capped.cost_cap_usd = 0.001;
    let mut p_cost = ScriptedProvider::new(vec![]);
    let cost_res = run_quality_benchmark(RunQualityBenchmarkOptions {
        allow_live: true,
        run_id: "cost-cap-pilot",
        output_path: &dir.path().join("cost.jsonl"),
        cases: &cases,
        models: vec![QualityBenchmarkModel {
            provider_alias: "openai".into(),
            protocol: "openai-chat-completions".into(),
            model_id: "judge-model".into(),
            provider: &mut p_cost,
            pricing: QualityBenchmarkPricing {
                input_usd_per_million_tokens: 100.0,
                output_usd_per_million_tokens: 200.0,
            },
            temperature_supported: Some(true),
            reasoning_tier_supported: Some(false),
        }],
        identity: QualityBenchmarkIdentity {
            vesicle_commit: &"c".repeat(40),
            corpus_sha256: &"d".repeat(64),
            runtime: &runtime,
        },
        policy: &cost_capped,
    })
    .unwrap();
    assert!(cost_res.evaluations.is_empty());
    assert_eq!(
        cost_res.stopped_early[0].reason,
        "budget reserved: cost cap"
    );
}
