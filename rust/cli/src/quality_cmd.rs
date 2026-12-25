use std::{
    collections::VecDeque,
    env,
    ffi::OsString,
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vesicle_agent_loop::provider::{ProviderAdapter, VesicleRequest, VesicleResponse};
use vesicle_config::{Dotenv, ProviderRegistry, user_directory};
use vesicle_harness::{QualityMode, bundled_root, load_selection};
use vesicle_providers::{
    CoreProviderAdapter, ProviderAdapterConfig, ReasoningTier, create_core_provider_adapter,
    load_provider_proxy_policy_from_dotenv,
};
use vesicle_quality::{
    QualityBenchmarkIdentity, QualityBenchmarkModel, QualityDecisionAction, QualityRewriteState,
    RunQualityBenchmarkOptions, evaluate_bound_quality, load_quality_runtime_from_pack,
    parse_benchmark_corpus, parse_benchmark_plan, quality_mode_for_engine, recover_pending_quality,
    run_quality_benchmark, settle_quality_decision,
};
use vesicle_session::SessionError;

pub const USAGE: &str = "Usage: vesicle-rust-dev quality check [--engine ID] [--mode MODE] [--file PATH | --text TEXT] [--project DIR]\n       vesicle-rust-dev quality benchmark --plan PATH --corpus PATH --output PATH --report PATH [--allow-live] [--fixture-responses PATH] [--project DIR]\n       vesicle-rust-dev quality recover --session ID [--project DIR]\n       vesicle-rust-dev quality settle --session ID --engine ENGINE --action accept|stop|retry [--project DIR]\n";

pub fn run(args: &[OsString]) -> Result<Value, SessionError> {
    let Some((action, rest)) = args.split_first() else {
        return Err(err(
            "quality.invalid_arguments",
            "Missing quality subcommand (check | benchmark | recover | settle).",
        ));
    };
    match action.to_str() {
        Some("check") => run_check(rest),
        Some("benchmark") => run_benchmark(rest),
        Some("recover") => run_recover(rest),
        Some("settle") => run_settle(rest),
        _ => Err(err(
            "quality.invalid_arguments",
            "Unknown quality subcommand. Expected check, benchmark, recover, or settle.",
        )),
    }
}

fn run_check(args: &[OsString]) -> Result<Value, SessionError> {
    let mut engine: Option<String> = None;
    let mut mode_override: Option<QualityMode> = None;
    let mut file_path: Option<PathBuf> = None;
    let mut text: Option<String> = None;
    let mut project: Option<PathBuf> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--engine") => {
                set_once(&mut engine, next_str(&mut iter, "--engine")?, "--engine")?
            }
            Some("--mode") => {
                let raw = next_str(&mut iter, "--mode")?;
                set_once(&mut mode_override, parse_mode(&raw)?, "--mode")?;
            }
            Some("--file") => set_once(
                &mut file_path,
                PathBuf::from(next_str(&mut iter, "--file")?),
                "--file",
            )?,
            Some("--text") => set_once(&mut text, next_str(&mut iter, "--text")?, "--text")?,
            Some("--project") => set_once(
                &mut project,
                PathBuf::from(next_str(&mut iter, "--project")?),
                "--project",
            )?,
            _ => {
                return Err(err(
                    "quality.invalid_arguments",
                    "Unexpected argument for quality check.",
                ));
            }
        }
    }

    let engine = engine.unwrap_or_else(|| "runtime".into());
    let content = match (file_path, text) {
        (Some(path), None) => fs::read_to_string(&path).map_err(|e| {
            err(
                "quality.read_failed",
                format!("Cannot read input file: {e}"),
            )
        })?,
        (None, Some(t)) => t,
        _ => {
            return Err(err(
                "quality.invalid_arguments",
                "Provide exactly one of --file or --text.",
            ));
        }
    };

    let project_dir = resolve_project(project)?;
    let (runtime, _) = load_active_quality(&project_dir)?;
    let mode = mode_override.unwrap_or_else(|| quality_mode_for_engine(Some(&runtime), &engine));
    let mut state = QualityRewriteState::default();
    let bound = evaluate_bound_quality(&runtime, &engine, mode, &content, 0, &mut state, None)
        .map_err(|e| err(e.code, e.message))?;

    match bound {
        Some(result) => Ok(json!({
            "engine": engine,
            "mode": result.event.mode,
            "decision": result.decision,
            "outcome": result.outcome,
            "action": result.action,
            "candidateHash": result.evaluation.candidate_hash,
            "detectorStatus": result.evaluation.detector_status,
            "findings": result.evaluation.findings,
            "blockingFindings": result.evaluation.blocking_findings,
            "event": result.event,
        })),
        None => Ok(json!({
            "engine": engine,
            "mode": "off",
            "skipped": true,
        })),
    }
}

fn run_benchmark(args: &[OsString]) -> Result<Value, SessionError> {
    let mut allow_live = false;
    let mut plan_path: Option<PathBuf> = None;
    let mut corpus_path: Option<PathBuf> = None;
    let mut output_path: Option<PathBuf> = None;
    let mut report_path: Option<PathBuf> = None;
    let mut fixture_path: Option<PathBuf> = None;
    let mut project: Option<PathBuf> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--allow-live") => {
                if allow_live {
                    return Err(err("quality.duplicate_flag", "Duplicate --allow-live."));
                }
                allow_live = true;
            }
            Some("--plan") => set_once(
                &mut plan_path,
                PathBuf::from(next_str(&mut iter, "--plan")?),
                "--plan",
            )?,
            Some("--corpus") => set_once(
                &mut corpus_path,
                PathBuf::from(next_str(&mut iter, "--corpus")?),
                "--corpus",
            )?,
            Some("--output") => set_once(
                &mut output_path,
                PathBuf::from(next_str(&mut iter, "--output")?),
                "--output",
            )?,
            Some("--report") => set_once(
                &mut report_path,
                PathBuf::from(next_str(&mut iter, "--report")?),
                "--report",
            )?,
            Some("--fixture-responses") => set_once(
                &mut fixture_path,
                PathBuf::from(next_str(&mut iter, "--fixture-responses")?),
                "--fixture-responses",
            )?,
            Some("--project") => set_once(
                &mut project,
                PathBuf::from(next_str(&mut iter, "--project")?),
                "--project",
            )?,
            _ => {
                return Err(err(
                    "quality.invalid_arguments",
                    "Unexpected argument for quality benchmark.",
                ));
            }
        }
    }

    if !allow_live {
        return Err(err(
            "quality.benchmark_authorization_required",
            "Refusing provider calls without --allow-live. Benchmark runs may incur provider charges.",
        ));
    }

    let plan_path = plan_path.ok_or_else(|| err("quality.missing_flag", "Missing --plan."))?;
    let corpus_path =
        corpus_path.ok_or_else(|| err("quality.missing_flag", "Missing --corpus."))?;
    let output_path =
        output_path.ok_or_else(|| err("quality.missing_flag", "Missing --output."))?;
    let report_path =
        report_path.ok_or_else(|| err("quality.missing_flag", "Missing --report."))?;

    let cwd = env::current_dir().map_err(|e| err("quality.io_error", e.to_string()))?;
    let abs_corpus = normalize_path(&cwd, &corpus_path);
    let abs_output = normalize_path(&cwd, &output_path);
    let abs_report = normalize_path(&cwd, &report_path);
    let cmp_corpus = comparable_path_key(&abs_corpus);
    let cmp_output = comparable_path_key(&abs_output);
    let cmp_report = comparable_path_key(&abs_report);
    if cmp_corpus == cmp_output || cmp_corpus == cmp_report || cmp_output == cmp_report {
        return Err(err(
            "quality.distinct_paths_required",
            "Corpus, append-only output, and report paths must be distinct.",
        ));
    }

    let plan_source = fs::read_to_string(&plan_path).map_err(|e| {
        err(
            "quality.read_failed",
            format!("Cannot read benchmark plan: {e}"),
        )
    })?;
    let corpus_source = fs::read_to_string(&abs_corpus).map_err(|e| {
        err(
            "quality.read_failed",
            format!("Cannot read benchmark corpus: {e}"),
        )
    })?;
    let plan = parse_benchmark_plan(&plan_source).map_err(|e| err(e.code, e.message))?;
    let cases = parse_benchmark_corpus(&corpus_source, &abs_corpus.display().to_string())
        .map_err(|e| err(e.code, e.message))?;

    let project_dir = resolve_project(project)?;
    let (runtime, _) = load_active_quality(&project_dir)?;
    if runtime.judge.is_none() {
        return Err(err(
            "quality.missing_judge_contract",
            "The active verified Harness does not provide a Semantic Judge contract.",
        ));
    }

    let commit = resolve_git_commit(&project_dir, &cwd)?;
    let corpus_sha256 = sha256_hex(corpus_source.as_bytes());
    let identity = QualityBenchmarkIdentity {
        vesicle_commit: &commit,
        corpus_sha256: &corpus_sha256,
        runtime: &runtime,
    };

    let run_result = if let Some(fixture_path) = fixture_path {
        let fixture_source = fs::read_to_string(&fixture_path).map_err(|e| {
            err(
                "quality.read_failed",
                format!("Cannot read fixture responses: {e}"),
            )
        })?;
        let scripted: Vec<VesicleResponse> =
            serde_json::from_str(&fixture_source).map_err(|e| {
                err(
                    "quality.invalid_fixture",
                    format!("Invalid fixture responses JSON: {e}"),
                )
            })?;
        let mut adapters: Vec<ScriptedAdapter> = plan
            .models
            .iter()
            .map(|_| ScriptedAdapter {
                responses: scripted.iter().cloned().collect(),
            })
            .collect();
        let models: Vec<QualityBenchmarkModel<'_>> = plan
            .models
            .iter()
            .zip(adapters.iter_mut())
            .map(|(entry, adapter)| QualityBenchmarkModel {
                provider_alias: entry.provider_alias.clone(),
                protocol: "openai-chat-completions".into(),
                model_id: entry.model_id.clone(),
                provider: adapter,
                pricing: entry.pricing.clone(),
                temperature_supported: Some(true),
                reasoning_tier_supported: Some(false),
            })
            .collect();
        run_quality_benchmark(RunQualityBenchmarkOptions {
            allow_live,
            run_id: &plan.run_id,
            output_path: &abs_output,
            cases: &cases,
            models,
            identity,
            policy: &plan.policy,
        })
        .map_err(|e| err(e.code, e.message))?
    } else {
        let mut live = build_live_benchmark_adapters(
            &plan.models,
            &project_dir,
            plan.policy.judge_timeout_ms,
        )?;
        let models: Vec<QualityBenchmarkModel<'_>> = plan
            .models
            .iter()
            .zip(live.iter_mut())
            .map(|(entry, adapter)| QualityBenchmarkModel {
                provider_alias: entry.provider_alias.clone(),
                protocol: adapter.protocol.clone(),
                model_id: entry.model_id.clone(),
                provider: &mut adapter.provider,
                pricing: entry.pricing.clone(),
                temperature_supported: adapter.temperature_supported,
                reasoning_tier_supported: adapter.reasoning_tier_supported,
            })
            .collect();
        run_quality_benchmark(RunQualityBenchmarkOptions {
            allow_live,
            run_id: &plan.run_id,
            output_path: &abs_output,
            cases: &cases,
            models,
            identity,
            policy: &plan.policy,
        })
        .map_err(|e| err(e.code, e.message))?
    };

    write_atomic_json(&abs_report, &run_result.report)?;
    Ok(json!({
        "runId": plan.run_id,
        "evaluations": run_result.evaluations.len(),
        "output": abs_output.display().to_string(),
        "report": abs_report.display().to_string(),
        "stoppedEarly": run_result.stopped_early,
    }))
}

struct LiveBenchmarkAdapter {
    provider: CoreProviderAdapter,
    protocol: String,
    temperature_supported: Option<bool>,
    reasoning_tier_supported: Option<bool>,
}

fn benchmark_protocol_name(protocol: &str) -> Result<&'static str, SessionError> {
    match protocol {
        "openai-chat-compatible" => Ok("openai-chat-completions"),
        "anthropic-messages" => Ok("anthropic-messages"),
        "gemini-generate-content" => Ok("gemini-generate-content"),
        _ => Err(err(
            "quality.unsupported_benchmark_protocol",
            format!("Unsupported benchmark provider protocol {protocol}."),
        )),
    }
}

fn build_live_benchmark_adapters(
    plan_models: &[vesicle_quality::QualityBenchmarkPlanModel],
    project_dir: &Path,
    judge_timeout_ms: u32,
) -> Result<Vec<LiveBenchmarkAdapter>, SessionError> {
    let registry = ProviderRegistry::load().map_err(|e| err(e.code, e.code))?;
    let environment = Dotenv::load().map_err(|e| err(e.code, e.code))?;
    let proxy_policy = load_provider_proxy_policy_from_dotenv(&environment)
        .map_err(|e| err("quality.invalid_proxy", e.to_string()))?;

    let mut adapters = Vec::with_capacity(plan_models.len());
    for entry in plan_models {
        let selected = registry
            .select(Some(&entry.provider_alias), Some(&entry.model_id))
            .map_err(|e| err(e.code, e.code))?;
        let protocol = benchmark_protocol_name(&selected.profile.protocol)?.to_owned();
        let api_key = selected
            .credential(&environment)
            .ok_or_else(|| {
                err(
                    "quality.missing_credentials",
                    format!("Missing API key for {}.", selected.profile.api_key_env),
                )
            })?
            .into_owned();
        let temperature_supported = selected.model.capabilities.get("temperature").copied();
        let reasoning_tier_supported = selected
            .model
            .capabilities
            .get("reasoningEffort")
            .or_else(|| selected.model.capabilities.get("reasoningTier"))
            .copied();
        let mut config = ProviderAdapterConfig::from_registry(&selected, api_key)
            .map_err(|msg| err("quality.provider_config_invalid", msg))?;
        config.proxy_policy = Some(proxy_policy.clone());
        config.project_root = Some(project_dir.to_path_buf());
        config.streaming = false;
        config.default_web_search = false;
        config.default_reasoning_tier =
            (reasoning_tier_supported == Some(true)).then_some(ReasoningTier::Off);
        config.request_timeout = Duration::from_millis(u64::from(judge_timeout_ms));
        let provider = create_core_provider_adapter(config)
            .map_err(|e| err("quality.provider_init_failed", e.to_string()))?;
        adapters.push(LiveBenchmarkAdapter {
            provider,
            protocol,
            temperature_supported,
            reasoning_tier_supported,
        });
    }
    Ok(adapters)
}

fn run_recover(args: &[OsString]) -> Result<Value, SessionError> {
    let mut session_id: Option<String> = None;
    let mut project: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--session") => set_once(
                &mut session_id,
                next_str(&mut iter, "--session")?,
                "--session",
            )?,
            Some("--project") => set_once(
                &mut project,
                PathBuf::from(next_str(&mut iter, "--project")?),
                "--project",
            )?,
            _ => {
                return Err(err(
                    "quality.invalid_arguments",
                    "Unexpected argument for quality recover.",
                ));
            }
        }
    }
    let session_id = session_id.ok_or_else(|| err("quality.missing_flag", "Missing --session."))?;
    let project_dir = resolve_project(project)?;
    let recovered =
        recover_pending_quality(&project_dir, &session_id).map_err(|e| err(e.code, e.message))?;
    Ok(json!({
        "pendingDecision": recovered.decision,
        "pendingRewrite": recovered.rewrite,
    }))
}

fn run_settle(args: &[OsString]) -> Result<Value, SessionError> {
    let mut session_id: Option<String> = None;
    let mut engine: Option<String> = None;
    let mut action: Option<QualityDecisionAction> = None;
    let mut project: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--session") => set_once(
                &mut session_id,
                next_str(&mut iter, "--session")?,
                "--session",
            )?,
            Some("--engine") => {
                set_once(&mut engine, next_str(&mut iter, "--engine")?, "--engine")?
            }
            Some("--action") => {
                let raw = next_str(&mut iter, "--action")?;
                let parsed = match raw.as_str() {
                    "accept" => QualityDecisionAction::Accept,
                    "stop" => QualityDecisionAction::Stop,
                    "retry" => QualityDecisionAction::Retry,
                    _ => {
                        return Err(err(
                            "quality.invalid_action",
                            format!(
                                "Unsupported quality action: {raw}. Expected accept, stop, or retry."
                            ),
                        ));
                    }
                };
                set_once(&mut action, parsed, "--action")?;
            }
            Some("--project") => set_once(
                &mut project,
                PathBuf::from(next_str(&mut iter, "--project")?),
                "--project",
            )?,
            _ => {
                return Err(err(
                    "quality.invalid_arguments",
                    "Unexpected argument for quality settle.",
                ));
            }
        }
    }
    let session_id = session_id.ok_or_else(|| err("quality.missing_flag", "Missing --session."))?;
    let engine = engine.ok_or_else(|| err("quality.missing_flag", "Missing --engine."))?;
    let action = action.ok_or_else(|| err("quality.missing_flag", "Missing --action."))?;
    let project_dir = resolve_project(project)?;
    let (runtime, _) = load_active_quality(&project_dir)?;
    let settled =
        settle_quality_decision(&project_dir, &session_id, &runtime, &engine, action, None)
            .map_err(|e| err(e.code, e.message))?;
    match settled {
        vesicle_quality::QualityDecisionSettlement::Accepted { warning_id } => {
            Ok(json!({ "outcome": "accepted", "warningId": warning_id }))
        }
        vesicle_quality::QualityDecisionSettlement::Stopped { warning_id } => {
            Ok(json!({ "outcome": "stopped", "warningId": warning_id }))
        }
        vesicle_quality::QualityDecisionSettlement::RetryAuthorized {
            warning_id,
            feedback,
            ..
        } => Ok(json!({
            "outcome": "retry_authorized",
            "warningId": warning_id,
            "feedback": feedback,
        })),
    }
}

struct ScriptedAdapter {
    responses: VecDeque<VesicleResponse>,
}

impl ProviderAdapter for ScriptedAdapter {
    fn complete(&mut self, _request: &VesicleRequest<'_>) -> Result<VesicleResponse, String> {
        self.responses
            .pop_front()
            .ok_or_else(|| "Scripted benchmark adapter exhausted.".into())
    }
}

fn load_active_quality(
    project: &Path,
) -> Result<(vesicle_quality::QualityRuntimeContext, PathBuf), SessionError> {
    let user = user_directory().map_err(|code| err(code, "User config directory unavailable."))?;
    let bundle = resolve_bundle_root(project)?;
    let selection = load_selection(project, Path::new(&user), &bundle)
        .map_err(|code| err(code, format!("Harness verification failed: {code}")))?;
    let runtime = load_quality_runtime_from_pack(&selection.pack, &selection.baseline_directory)
        .map_err(|e| err(e.code, e.message))?;
    Ok((runtime, selection.baseline_directory))
}

fn resolve_bundle_root(project: &Path) -> Result<PathBuf, SessionError> {
    if project.join("harness-manifest.json").is_file() {
        return Ok(project.to_path_buf());
    }
    bundled_root().map_err(|code| err(code, "Bundled Harness root is unavailable."))
}

fn resolve_project(explicit: Option<PathBuf>) -> Result<PathBuf, SessionError> {
    match explicit {
        Some(dir) => Ok(dir),
        None => env::current_dir().map_err(|e| err("quality.io_error", e.to_string())),
    }
}

fn resolve_git_commit(project: &Path, cwd: &Path) -> Result<String, SessionError> {
    for dir in [project, cwd] {
        let Ok(output) = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
        else {
            continue;
        };
        if output.status.success() {
            let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if commit.len() == 40
                && commit
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Ok(commit);
            }
        }
    }
    Err(err(
        "quality.commit_unavailable",
        "Cannot resolve the current Vesicle commit for benchmark identity.",
    ))
}

fn parse_mode(raw: &str) -> Result<QualityMode, SessionError> {
    match raw {
        "off" => Ok(QualityMode::Off),
        "observe" => Ok(QualityMode::Observe),
        "rewrite" => Ok(QualityMode::Rewrite),
        "strict" => Ok(QualityMode::Strict),
        "analyze" => Ok(QualityMode::Analyze),
        _ => Err(err(
            "quality.invalid_mode",
            format!("Unsupported quality mode: {raw}."),
        )),
    }
}

fn set_once<T>(slot: &mut Option<T>, value: T, flag: &str) -> Result<(), SessionError> {
    if slot.is_some() {
        return Err(err("quality.duplicate_flag", format!("Duplicate {flag}.")));
    }
    *slot = Some(value);
    Ok(())
}

fn next_str(iter: &mut std::slice::Iter<'_, OsString>, flag: &str) -> Result<String, SessionError> {
    iter.next()
        .and_then(|v| v.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            err(
                "quality.missing_value",
                format!("Missing value for {flag}."),
            )
        })
}

/// Absolutize, lexically collapse `.` and `..`, and canonicalize the deepest
/// existing ancestor so equivalent paths (e.g. `a/../out.jsonl` and `out.jsonl`)
/// normalize identically even before the target file exists.
fn normalize_path(cwd: &Path, path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let collapsed = collapse_lexical(&absolute);
    if let Ok(canon) = fs::canonicalize(&collapsed) {
        return canon;
    }
    let mut existing = collapsed.clone();
    let mut tail = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(OsString::from) else {
            return collapsed;
        };
        tail.push(name);
        if !existing.pop() {
            return collapsed;
        }
    }
    let mut resolved = fs::canonicalize(&existing).unwrap_or(existing);
    for segment in tail.into_iter().rev() {
        resolved.push(segment);
    }
    resolved
}

fn collapse_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn comparable_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if cfg!(windows) {
        raw.replace('\\', "/").to_ascii_lowercase()
    } else {
        raw.into_owned()
    }
}

fn write_atomic_json(path: &Path, value: &Value) -> Result<(), SessionError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| err("quality.io_error", e.to_string()))?;
    let mut staged = tempfile::Builder::new()
        .prefix(".quality-report-")
        .tempfile_in(parent)
        .map_err(|e| err("quality.io_error", e.to_string()))?;
    serde_json::to_writer_pretty(&mut staged, value)
        .map_err(|e| err("quality.serialize_failed", e.to_string()))?;
    staged
        .write_all(b"\n")
        .and_then(|_| staged.as_file().sync_all())
        .map_err(|e| err("quality.io_error", e.to_string()))?;
    staged
        .persist(path)
        .map_err(|e| err("quality.io_error", e.error.to_string()))?;
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn err(code: &'static str, message: impl Into<String>) -> SessionError {
    SessionError::new(code, message)
}
