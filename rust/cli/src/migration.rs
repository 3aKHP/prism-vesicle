//! Offline migration preflight composed in the host, above the session store.

use std::{ffi::OsString, path::Path};

use serde::Serialize;
use serde_json::{Value, json};
use vesicle_config::{Dotenv, ProviderConfig, ProviderRegistry, user_directory};
use vesicle_harness::{AssetStack, EngineProfile, Selection, bundled_root, load_selection};
use vesicle_session::{
    MigrationPlan, SessionError, SnapshotOptions, load_session_records, migrate_session,
    project_session_records,
};

use crate::{
    prompt,
    session::{string, usage},
};

mod history;
mod skills;

#[derive(Serialize)]
struct Finding {
    severity: &'static str,
    layer: &'static str,
    message: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Report<'a> {
    session_id: &'a str,
    engine: String,
    #[serde(skip_serializing_if = "Value::is_null")]
    from: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    to: Value,
    findings: Vec<Finding>,
    verdict: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    skill_refreeze: Option<Value>,
}

impl Report<'_> {
    fn block(&mut self, layer: &'static str, message: impl Into<String>) {
        self.verdict = "blocking";
        self.findings.push(Finding {
            severity: "blocking",
            layer,
            message: message.into(),
        });
    }

    fn warn(&mut self, layer: &'static str, message: impl Into<String>) {
        if self.verdict == "clean" {
            self.verdict = "warning";
        }
        self.findings.push(Finding {
            severity: "warning",
            layer,
            message: message.into(),
        });
    }

    fn plan(self) -> Result<MigrationPlan, SessionError> {
        if self.verdict == "blocking" {
            let messages = self
                .findings
                .iter()
                .filter(|finding| finding.severity == "blocking")
                .map(|finding| format!("{}: {}", finding.layer, finding.message))
                .collect::<Vec<_>>()
                .join(" ");
            return Err(SessionError::new("migration.preflight_blocked", messages));
        }
        let mut layers = Vec::new();
        for finding in &self.findings {
            if !layers.contains(&finding.layer) {
                layers.push(finding.layer);
            }
        }
        Ok(MigrationPlan {
            from: self.from,
            to: self.to,
            preflight: json!({"verdict": self.verdict, "warningCount": self.findings.len(), "layers": layers}),
            skills: self
                .skill_refreeze
                .and_then(|mut freeze| freeze.as_object_mut()?.remove("snapshot")),
        })
    }
}

pub(super) fn preflight(root: &Path, id: &str) -> Value {
    let records = load_session_records(root, id);
    json!(report_with_dirs(
        root,
        id,
        None,
        None,
        records.as_deref().map_err(|error| error.message.as_str())
    ))
}

pub(crate) fn preflight_at(
    root: &Path,
    id: &str,
    user_config_dir: &Path,
    bundle_dir: &Path,
) -> Value {
    let records = load_session_records(root, id);
    json!(report_with_dirs(
        root,
        id,
        Some(user_config_dir),
        Some(bundle_dir),
        records.as_deref().map_err(|error| error.message.as_str())
    ))
}

pub(super) fn commit(root: &Path, id: &str, flags: &[OsString]) -> Result<Value, SessionError> {
    commit_with_dirs(root, id, None, None, flags)
}

pub(crate) fn commit_at(
    root: &Path,
    id: &str,
    user_config_dir: &Path,
    bundle_dir: &Path,
    flags: &[OsString],
) -> Result<Value, SessionError> {
    commit_with_dirs(root, id, Some(user_config_dir), Some(bundle_dir), flags)
}

fn commit_with_dirs(
    root: &Path,
    id: &str,
    user_config_dir: Option<&Path>,
    bundle_dir: Option<&Path>,
    mut flags: &[OsString],
) -> Result<Value, SessionError> {
    let mut confirmed = false;
    let mut expected_head = None;
    let mut fault = false;
    while !flags.is_empty() {
        match flags {
            [flag, rest @ ..] if flag == "--confirm" && !confirmed => {
                confirmed = true;
                flags = rest;
            }
            [flag, head, rest @ ..] if flag == "--expected-head" && expected_head.is_none() => {
                expected_head = Some(string(head)?);
                flags = rest;
            }
            [flag, rest @ ..] if flag == "--fault-after-archive" && !fault => {
                fault = true;
                flags = rest;
            }
            _ => return Err(usage()),
        }
    }
    if !confirmed {
        return Err(SessionError::new(
            "migration.confirmation_required",
            "Pass --confirm to archive and rebind the session.",
        )
        .in_phase("confirmation"));
    }
    migrate_session(root, id, expected_head, fault, |records| {
        report_with_dirs(root, id, user_config_dir, bundle_dir, Ok(records)).plan()
    })
}

fn report_with_dirs<'a>(
    root: &Path,
    id: &'a str,
    user_config_override: Option<&Path>,
    bundle_override: Option<&Path>,
    records: Result<&[Value], &str>,
) -> Report<'a> {
    let mut report = Report {
        session_id: id,
        engine: "etl".into(),
        from: Value::Null,
        to: Value::Null,
        findings: Vec::new(),
        verdict: "clean",
        skill_refreeze: None,
    };
    let baseline = || {
        let user = match user_config_override {
            Some(dir) => dir.to_path_buf(),
            None => Path::new(&user_directory()?).to_path_buf(),
        };
        let bundle = match bundle_override {
            Some(dir) => dir.to_path_buf(),
            None => bundled_root()?,
        };
        let selection = load_selection(root, &user, &bundle)?;
        Ok::<_, &'static str>((user, bundle, selection))
    };
    let (user, bundle, selection) = match baseline() {
        Ok(value) => value,
        Err(error) => {
            report.block(
                "resume",
                format!("The active Harness baseline could not be verified: {error}."),
            );
            return report;
        }
    };
    report.to = selection.identity.session_identity();
    let records = match records {
        Ok(records) => records,
        Err(error) => {
            report.block(
                "resume",
                format!("The session transcript cannot be read: {error}"),
            );
            return report;
        }
    };
    if records
        .first()
        .is_some_and(|record| record["metadata"]["kind"] == "subagent-session")
    {
        report.block("resume", "SubAgent child sessions cannot be migrated.");
        return report;
    }
    let snapshot = match project_session_records(id, records, SnapshotOptions::default()) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            report.block(
                "resume",
                format!("The session transcript cannot be projected: {error}"),
            );
            return report;
        }
    };
    let engine = snapshot["engine"].as_str().unwrap_or("etl");
    report.engine = engine.into();
    report.from = snapshot["harness"].clone();

    if let Err(error) = verify_session_attachments(root, records) {
        report.block(
            "resume",
            format!(
                "Session attachments could not be verified ({}): {error}",
                error.code
            ),
        );
    }
    let user = user.as_path();
    let stack = AssetStack::new(&selection, root, user, &bundle);
    let (profile, system, _) = match prompt::load_engine_prompt(&stack, engine) {
        Ok(value) => value,
        Err(error) => {
            report.block("resume", format!("Engine \"{engine}\" or its prompt cannot resolve under the target Harness: {}.", error.code));
            return report;
        }
    };
    if let Some(gate) = snapshot["pendingGate"]["gate"]["gate"].as_str()
        && !profile.stop_gates.iter().any(|candidate| candidate == gate)
    {
        report.block(
            "resume",
            format!("The paused gate \"{gate}\" is not declared by engine \"{engine}\"."),
        );
    }
    if let Some(target) = snapshot["pendingEngineSwitch"]["request"]["targetEngine"].as_str()
        && prompt::load_engine_prompt(&stack, target).is_err()
    {
        report.block(
            "resume",
            format!(
                "The pending engine switch to \"{target}\" cannot resolve under the target Harness."
            ),
        );
    }
    if snapshot.get("pendingDelegationRetry").is_some() {
        report.block(
            "resume",
            "Resolve or abandon the pending SubAgent delegation retry before migrating.",
        );
    }

    let selection_fields = &snapshot["providerSelection"];
    let registry = match user_config_override {
        Some(dir) => std::fs::read_to_string(dir.join("providers.yaml"))
            .ok()
            .and_then(|raw| ProviderRegistry::parse(&raw).ok()),
        None => ProviderRegistry::load().ok(),
    };
    let provider = registry.as_ref().and_then(|registry| {
        registry
            .select(
                selection_fields["provider"].as_str(),
                selection_fields["model"].as_str(),
            )
            .or_else(|_| registry.select(None, None))
            .ok()
    });
    let window = provider
        .as_ref()
        .and_then(|config| config.model.limits.as_ref()?.context_window);
    let fresh = prompt::catalog::resolve(engine, &stack, root, user, &bundle, window);
    let persisted = snapshot.get("skillCatalogSnapshot");
    let active = snapshot["records"].as_array().expect("projected records");
    skills::record_drift(&mut report, persisted, fresh.snapshot(), active);
    quality_findings(&mut report, &selection, &snapshot);

    let system = vesicle_instructions::InstructionEngine::active(engine).map_or_else(
        || system.clone(),
        |engine| {
            vesicle_instructions::compose_system_prompt_with_instructions(
                &system,
                vesicle_instructions::InstructionRoots {
                    user,
                    project: root,
                },
                engine,
            )
            .0
        },
    );
    let Some(provider) = provider else {
        report.warn(
            "serializer",
            "Provider configuration is unavailable; the serializer dry-run was skipped.",
        );
        return report;
    };
    let sendable = match project_session_records(
        id,
        records,
        SnapshotOptions {
            synthesize_dangling_tool_results: true,
            ..SnapshotOptions::default()
        },
    ) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            report.warn(
                "serializer",
                format!("The sendable projection could not be rebuilt: {error}"),
            );
            return report;
        }
    };
    let messages = sendable["messages"].as_array().expect("projected messages");
    let vision = provider.model.capabilities.get("vision") == Some(&true);
    if !vision
        && messages.iter().any(|message| {
            message["images"]
                .as_array()
                .is_some_and(|images| !images.is_empty())
        })
    {
        report.warn("serializer", "Image attachments could not be materialized; the serializer dry-run ran without them: The selected model does not declare capabilities.vision: true; image attachments were not sent.");
    }
    if let Some(tool) = snapshot["pendingPermission"]["toolName"].as_str()
        && !permission_tool_is_available(
            tool,
            &profile,
            &provider,
            vision,
            fresh.count != 0,
            user_config_override,
        )
    {
        report.warn("resume", format!("The pending permission request for \"{tool}\" is not part of the resolved tool surface; it will surface as a failed call on continuation."));
    }
    let (layer, violations) = history::violations(&provider, messages);
    for message in violations {
        report.block(layer, message);
    }
    let prompt_bytes = system.len() + fresh.block.len();
    if let Some(warning) = history::budget_warning(provider.model, messages, prompt_bytes) {
        report.warn("budget", warning);
    }
    report
}

fn permission_tool_is_available(
    tool: &str,
    profile: &EngineProfile,
    provider: &ProviderConfig<'_>,
    vision: bool,
    skills: bool,
    user_config_override: Option<&Path>,
) -> bool {
    // Migration preflight includes Agent definitions even when Stage has no built-ins.
    if prompt::AGENT_TOOLS.contains(&tool) {
        return true;
    }
    let tavily = match user_config_override {
        Some(dir) => std::fs::read_to_string(dir.join(".env"))
            .ok()
            .and_then(|raw| Dotenv::parse(&raw).ok())
            .is_some_and(|dotenv| dotenv.effective_value("TAVILY_API_KEY").is_some()),
        None => {
            Dotenv::load().is_ok_and(|dotenv| dotenv.effective_value("TAVILY_API_KEY").is_some())
        }
    };
    let admits_search = match provider.profile.protocol.as_str() {
        "gemini-generate-content" => true,
        "openai-responses" => matches!(
            provider.profile.responses_profile.as_deref(),
            Some("openai-public" | "deepseek-subset-2026-08-19")
        ),
        _ => false,
    };
    let builtin_search = admits_search
        && provider.model.web_search_default == Some(true)
        && provider.model.capabilities.get("builtinWebSearch") == Some(&true);
    prompt::tools(
        profile,
        None,
        prompt::ToolSurface {
            vision,
            tavily,
            builtin_search,
            skills,
        },
    )
    .contains(&tool)
}

fn verify_session_attachments(root: &Path, records: &[Value]) -> Result<(), SessionError> {
    // Include checkpoint replacement messages on inactive branches as well as ordinary records.
    let references: Vec<_> = records
        .iter()
        .flat_map(|record| {
            let metadata = &record["metadata"];
            std::iter::once(metadata.get("images")).chain(
                metadata["checkpoint"]["replacementMessages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|message| message.get("images")),
            )
        })
        .flatten()
        .map(|images| json!({"metadata": {"images": images}}))
        .collect();
    vesicle_attachments::verify(root, &references).map_err(SessionError::attachment)?;
    Ok(())
}

fn quality_findings(report: &mut Report<'_>, selection: &Selection, snapshot: &Value) {
    let pending_rewrite = snapshot.get("pendingQualityRewrite");
    let pending_decision = snapshot.get("pendingQualityDecision");
    if pending_rewrite.is_none() && pending_decision.is_none() {
        return;
    }
    let inventory = selection.pack.inventory();
    let rule: Option<Value> = inventory
        .manifest()
        .rule_modules
        .iter()
        .find(|module| module.id == "anti-ai-flavor")
        .and_then(|module| serde_json::from_slice(inventory.asset(&module.manifest)?).ok());
    let identity = &selection.identity;
    let matches = |state: &Value| {
        rule.as_ref().is_some_and(|rule| {
            state["packId"] == identity.pack_id
                && state["packVersion"] == identity.pack_version
                && state["manifestSha256"] == identity.manifest_sha256
                && state["ruleVersion"] == rule["version"]
                && state["ruleSourceHash"] == rule["sourceHash"]
        })
    };
    if pending_rewrite.is_some_and(|pending| !matches(pending)) {
        report.warn("resume", "The pending quality retry will be forfeited because it belongs to a different Harness or Rule Pack.");
    }
    if pending_decision.is_some_and(|pending| !matches(&pending["qualityState"])) {
        report.warn("resume", "The pending quality decision keeps its warning but cannot retry under the new Harness.");
    }
}
