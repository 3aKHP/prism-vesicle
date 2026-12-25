use std::{
    collections::HashMap,
    ffi::OsString,
    io::{self, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use vesicle_compact::{
    BudgetInputs, Cancellation, CompactSession, CompactionBackend, CompactionSummarizer,
    ModelLimits, ModelRef, NativeCompactionHook, SummaryError, VesicleRequest,
    compact_conversation_from_point, compact_conversation_with_skills, estimate_request_tokens,
    evaluate_budget_check, inspect_context_status, project_occupancy,
    resolve_auto_compact_activation,
};
use vesicle_config::{Dotenv, ProviderRegistry, user_directory};
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_providers::{
    OpenAiResponsesAdapter, ProviderAdapterConfig, ProviderProtocol, ResponsesNativeCompactionHook,
    load_provider_proxy_policy_from_dotenv,
};
use vesicle_session::{
    SessionError, SnapshotHead, SnapshotOptions, load_session_records, load_session_snapshot,
    segment_session,
    title::{
        complete_title_generation, project_session_title, project_session_title_generation,
        project_session_title_usage, reset_session_title_generation, set_session_title,
        try_claim_title_generation,
    },
};
use vesicle_skills::{
    ResolveFilesystemSkillsOptions, SessionCatalogRegistry, parse_skill_catalog_snapshot,
    prepare_skill_compaction_reattach,
};

use crate::session::string;

pub(super) const USAGE: &str = "Usage: vesicle-rust-dev session segment PROJECT SESSION_ID [--head UUID]
       vesicle-rust-dev session context-status PROJECT SESSION_ID --limits-json JSON
       vesicle-rust-dev session compact PROJECT SESSION_ID [--cancel-before-publication] [--remote-compact] --engine ENGINE --summary-text TEXT [--provider ID | --provider-id ID] [--model MODEL] [--native-state-json JSON] [--instructions TEXT]
       vesicle-rust-dev session compact-from-point PROJECT SESSION_ID PIVOT_UUID --engine ENGINE --summary-text TEXT [--instructions TEXT]
       vesicle-rust-dev session title set PROJECT SESSION_ID --title TEXT
       vesicle-rust-dev session title reset|state PROJECT SESSION_ID
       vesicle-rust-dev session title claim PROJECT SESSION_ID [--now-ms MS]
       vesicle-rust-dev session title complete PROJECT SESSION_ID --claim-until TIME --expected-attempts N --outcome-json JSON
       vesicle-rust-dev session budget-check --budget-json JSON";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ScriptedSummary {
    pub summary_text: Option<String>,
    pub failure: Option<String>,
    #[serde(default)]
    pub cancelled: bool,
}

impl CompactionSummarizer for ScriptedSummary {
    fn summarize(
        &mut self,
        _: &VesicleRequest<'_>,
        cancellation: Cancellation<'_>,
    ) -> Result<String, SummaryError> {
        cancellation.check()?;
        if self.cancelled {
            return Err(SummaryError::Cancelled(
                "Scripted compaction cancelled.".into(),
            ));
        }
        if let Some(failure) = &self.failure {
            return Err(SummaryError::Failed(failure.clone()));
        }
        self.summary_text
            .clone()
            .ok_or_else(|| SummaryError::Failed("No scripted summary was supplied.".into()))
    }
}

struct ScriptedNative(Value);

fn cancel_at_publication() -> Result<(), SummaryError> {
    let handshake = || -> io::Result<()> {
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "checkpoint-ready")?;
        stdout.flush()?;
        let mut decision = [0];
        io::stdin().read_exact(&mut decision)?;
        if decision != [b'c'] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected cancellation byte.",
            ));
        }
        Ok(())
    };
    handshake().map_err(|error| SummaryError::Failed(error.to_string()))?;
    Err(SummaryError::Cancelled(
        "Compaction cancelled before checkpoint publication.".into(),
    ))
}

impl NativeCompactionHook for ScriptedNative {
    fn compact(
        &mut self,
        _: &VesicleRequest<'_>,
        _: Cancellation<'_>,
    ) -> Result<Option<Value>, SummaryError> {
        Ok(Some(self.0.clone()))
    }
}

pub(super) fn run(
    action: &str,
    root: &Path,
    id: &str,
    args: &[OsString],
) -> Result<Value, SessionError> {
    match action {
        "segment" => {
            let mut accepted = flags(args, &["--head"])?;
            match accepted.remove("--head") {
                Some(head) => {
                    let snapshot = load_session_snapshot(
                        root,
                        id,
                        SnapshotOptions {
                            head: SnapshotHead::At(head),
                            ..SnapshotOptions::default()
                        },
                    )?;
                    Ok(json!(segment_session(array(&snapshot["records"]))))
                }
                None => {
                    let snapshot = load_session_snapshot(root, id, SnapshotOptions::default())?;
                    Ok(json!(segment_session(array(&snapshot["records"]))))
                }
            }
        }
        "context-status" => {
            let accepted = flags(args, &["--limits-json"])?;
            let text = required(&accepted, "--limits-json")?;
            let mut budget: BudgetInputs = parse(text)?;
            let limits = budget.limits.unwrap_or(parse::<ModelLimits>(text)?);
            budget.limits = Some(limits);
            budget.config = budget.config.or(limits.auto_compact);
            let snapshot = load_session_snapshot(root, id, SnapshotOptions::default())?;
            let model = model_from(&snapshot, None, None);
            Ok(json!(inspect_context_status(&snapshot, &model, &budget)))
        }
        "compact" | "compact-from-point" => {
            let (pivot, args) = if action == "compact-from-point" {
                let (pivot, remaining) = args.split_first().ok_or_else(usage)?;
                (Some(string(pivot)?), remaining)
            } else {
                (None, args)
            };
            let mut cancel_before_publication = false;
            let mut remote_compact = false;
            let mut kv_args = Vec::with_capacity(args.len());
            for arg in args {
                if pivot.is_none() && arg == "--cancel-before-publication" {
                    if cancel_before_publication {
                        return Err(usage());
                    }
                    cancel_before_publication = true;
                } else if pivot.is_none() && arg == "--remote-compact" {
                    if remote_compact {
                        return Err(usage());
                    }
                    remote_compact = true;
                } else {
                    kv_args.push(arg.clone());
                }
            }
            let accepted = flags(
                &kv_args,
                &[
                    "--engine",
                    "--summary-text",
                    "--provider",
                    "--provider-id",
                    "--model",
                    "--native-state-json",
                    "--instructions",
                ],
            )?;
            if accepted.contains_key("--provider") && accepted.contains_key("--provider-id") {
                return Err(usage());
            }
            if remote_compact && accepted.contains_key("--native-state-json") {
                return Err(usage());
            }
            let engine = required(&accepted, "--engine")?;
            let mut summary = ScriptedSummary {
                summary_text: Some(required(&accepted, "--summary-text")?.into()),
                failure: None,
                cancelled: false,
            };
            let snapshot = load_session_snapshot(root, id, SnapshotOptions::default())?;
            let provider_flag = accepted
                .get("--provider")
                .or_else(|| accepted.get("--provider-id"))
                .copied();
            let model_flag = accepted.get("--model").copied();
            let mut model = model_from(&snapshot, provider_flag, model_flag);
            let mut context_window = None;
            let mut live_native: Option<ResponsesNativeCompactionHook> = if remote_compact {
                let (hook, resolved_model, window) =
                    build_remote_compaction_hook(root, id, &snapshot, provider_flag, model_flag)?;
                model = resolved_model;
                context_window = window;
                Some(hook)
            } else {
                None
            };
            let system = engine_prompt(root, engine)?;
            let session = CompactSession {
                root,
                session_id: id,
                engine,
                model: &model,
                system: &[system],
                generation: None,
                instructions: accepted.get("--instructions").copied(),
                context_window,
                cancellation: if cancel_before_publication {
                    Cancellation::AtPublication(cancel_at_publication)
                } else {
                    Cancellation::default()
                },
            };
            if let Some(pivot) = pivot {
                if accepted.contains_key("--native-state-json") {
                    return Err(usage());
                }
                return Ok(json!(compact_conversation_from_point(
                    &session,
                    pivot,
                    &mut summary
                )?));
            }
            let mut scripted_native = accepted
                .get("--native-state-json")
                .map(|text| parse(text).map(ScriptedNative))
                .transpose()?;
            let native_hook: Option<&mut dyn NativeCompactionHook> =
                match (live_native.as_mut(), scripted_native.as_mut()) {
                    (Some(hook), None) => Some(hook as &mut dyn NativeCompactionHook),
                    (None, Some(hook)) => Some(hook as &mut dyn NativeCompactionHook),
                    _ => None,
                };
            let mut backend = CompactionBackend {
                summarizer: &mut summary,
                native_hook,
            };
            let user_dir = user_directory().map_err(|code| SessionError::new(code, code))?;
            let persisted = snapshot
                .get("skillCatalogSnapshot")
                .and_then(parse_skill_catalog_snapshot);
            let catalog_registry = SessionCatalogRegistry::new();
            let skill_reattach = prepare_skill_compaction_reattach(
                root,
                Path::new(&user_dir),
                id,
                engine,
                array(&snapshot["records"]),
                persisted.as_ref(),
                context_window,
                &catalog_registry,
                &ResolveFilesystemSkillsOptions::default(),
            );
            Ok(json!(compact_conversation_with_skills(
                &session,
                &skill_reattach.reattach,
                &skill_reattach.lost,
                &mut backend
            )?))
        }
        _ => Err(usage()),
    }
}

pub(super) fn title(
    action: &str,
    root: &Path,
    id: &str,
    args: &[OsString],
) -> Result<Value, SessionError> {
    match action {
        "set" => {
            let accepted = flags(args, &["--title"])?;
            set_session_title(root, id, required(&accepted, "--title")?)
        }
        "reset" if args.is_empty() => reset_session_title_generation(root, id),
        "state" if args.is_empty() => {
            let records = load_session_records(root, id)?;
            Ok(json!({
                "title": project_session_title(&records),
                "generation": project_session_title_generation(&records),
                "auxiliaryUsage": project_session_title_usage(&records),
            }))
        }
        "claim" => {
            let accepted = flags(args, &["--now-ms"])?;
            let now = accepted.get("--now-ms").map_or_else(
                || {
                    Ok(SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .expect("current Unix time")
                        .as_millis() as i64)
                },
                |time| time.parse().map_err(|_| usage()),
            )?;
            Ok(json!(try_claim_title_generation(root, id, now)?))
        }
        "complete" | "record" => {
            let accepted = flags(
                args,
                &["--claim-until", "--expected-attempts", "--outcome-json"],
            )?;
            let expected = required(&accepted, "--expected-attempts")?
                .parse()
                .map_err(|_| usage())?;
            let outcome = parse(required(&accepted, "--outcome-json")?)?;
            Ok(
                json!({"completed": complete_title_generation(root, id, required(&accepted, "--claim-until")?, expected, outcome)?}),
            )
        }
        _ => Err(usage()),
    }
}

pub(super) fn budget(text: &str) -> Result<Value, SessionError> {
    let input: Value = parse(text)?;
    let budget: BudgetInputs = serde_json::from_value(input["budget"].clone())
        .map_err(|error| SessionError::new("compact.invalid_json", error.to_string()))?;
    Ok(json!({
        "activation": resolve_auto_compact_activation(&budget),
        "check": evaluate_budget_check(&budget),
        "occupancy": project_occupancy(&budget),
        "estimate": estimate_request_tokens(array(&input["messages"]), input["systemPrompt"].as_str(), array(&input["tools"])),
    }))
}

fn build_remote_compaction_hook(
    root: &Path,
    session_id: &str,
    snapshot: &Value,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<(ResponsesNativeCompactionHook, ModelRef, Option<f64>), SessionError> {
    let registry = ProviderRegistry::load().map_err(|err| {
        let mut session_err = SessionError::new(err.code, err.code);
        session_err.line = err.line;
        session_err
    })?;
    let selected_provider = provider.or_else(|| snapshot["providerSelection"]["provider"].as_str());
    let selected_model = model.or_else(|| snapshot["providerSelection"]["model"].as_str());
    let selected = registry
        .select(selected_provider, selected_model)
        .map_err(|err| {
            let mut session_err = SessionError::new(err.code, err.code);
            session_err.line = err.line;
            session_err
        })?;
    let environment = Dotenv::load().map_err(|err| {
        let mut session_err = SessionError::new(err.code, err.code);
        session_err.line = err.line;
        session_err
    })?;
    let api_key = selected
        .credential(&environment)
        .ok_or_else(|| {
            SessionError::new(
                "compact.missing_credentials",
                format!("Missing API key for {}.", selected.profile.api_key_env),
            )
        })?
        .into_owned();
    let mut config = ProviderAdapterConfig::from_registry(&selected, api_key)
        .map_err(|msg| SessionError::new("compact.provider_config_invalid", msg))?;
    if config.protocol != ProviderProtocol::OpenAiResponses {
        return Err(SessionError::new(
            "compact.remote_unsupported",
            format!(
                "Protocol '{}' does not support remote Responses compaction.",
                config.protocol
            ),
        ));
    }
    config.proxy_policy = Some(
        load_provider_proxy_policy_from_dotenv(&environment)
            .map_err(|err| SessionError::new("compact.invalid_proxy", err.to_string()))?,
    );
    config.project_root = Some(root.to_path_buf());
    config.session_id = Some(session_id.to_owned());
    let model_ref = ModelRef {
        provider: config.provider_id.clone(),
        model: config.model.clone(),
    };
    let context_window = selected
        .model
        .limits
        .as_ref()
        .and_then(|limits| limits.context_window);
    let adapter = OpenAiResponsesAdapter::new(config)
        .map_err(|err| SessionError::new("compact.provider_init_failed", err.to_string()))?;
    Ok((
        ResponsesNativeCompactionHook::new(adapter),
        model_ref,
        context_window,
    ))
}

fn model_from(snapshot: &Value, provider: Option<&str>, model: Option<&str>) -> ModelRef {
    let selected = &snapshot["providerSelection"];
    ModelRef {
        provider: provider
            .or_else(|| selected["provider"].as_str())
            .unwrap_or("scripted")
            .into(),
        model: model
            .or_else(|| selected["model"].as_str())
            .unwrap_or("fixture")
            .into(),
    }
}

fn engine_prompt(root: &Path, engine: &str) -> Result<String, SessionError> {
    let error = |code| SessionError::new(code, code);
    let config = user_directory().map_err(error)?;
    let config = Path::new(&config);
    let bundle = bundled_root().map_err(error)?;
    let selection = load_selection(root, config, &bundle).map_err(error)?;
    let assets = AssetStack::new(&selection, root, config, &bundle);
    let (_, system, _) =
        crate::prompt::load_engine_prompt(&assets, engine).map_err(SessionError::from)?;
    Ok(system)
}

fn flags<'a>(
    args: &'a [OsString],
    allowed: &[&str],
) -> Result<HashMap<&'a str, &'a str>, SessionError> {
    let mut flags = HashMap::new();
    let mut pairs = args.chunks_exact(2);
    for pair in &mut pairs {
        let key = string(&pair[0])?;
        if !allowed.contains(&key) || flags.insert(key, string(&pair[1])?).is_some() {
            return Err(usage());
        }
    }
    if !pairs.remainder().is_empty() {
        return Err(usage());
    }
    Ok(flags)
}

fn required<'a>(flags: &HashMap<&str, &'a str>, flag: &str) -> Result<&'a str, SessionError> {
    flags.get(flag).copied().ok_or_else(usage)
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub(super) fn parse<T: DeserializeOwned>(text: &str) -> Result<T, SessionError> {
    serde_json::from_str(text)
        .map_err(|error| SessionError::new("compact.invalid_json", error.to_string()))
}

fn usage() -> SessionError {
    SessionError::new("compact.invalid_arguments", USAGE)
}
