use std::{env, fmt::Write, path::Path};

use vesicle_config::{
    ConfigError, ConfigView, Dotenv, McpRegistry, ProviderRegistry, diagnostic_origin,
    permission_settings, provider_proxy_diagnostic, user_directory, validate_configuration,
};
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_session::InspectError;
use vesicle_skills::{
    ResolveFilesystemSkillsOptions, SkillDiagnosticKind, read_active_index,
    resolve_filesystem_skills,
};

pub(super) fn run() -> Result<String, InspectError> {
    let configuration = user_directory().map_err(error)?;
    let project = env::current_dir().map_err(|_| error("config.project_unavailable"))?;
    let mut report = format!(
        "Prism Vesicle Doctor\nRuntime: Rust {}\nProject: {}\nConfig: {}\n",
        env!("VESICLE_PRODUCT_VERSION"),
        project.display(),
        configuration
    );
    let validation = validate_configuration().map_err(config_error)?;
    for result in &validation.results {
        let detail = if result.ok { "valid" } else { &result.detail };
        let _ = writeln!(report, "Configuration {}: {detail}", result.file);
    }
    provider(&mut report);
    if let Ok(permissions) = permission_settings() {
        let mode = permissions.mode;
        let shell = if permissions.shell_exec {
            "enabled; permission mode applies"
        } else {
            "disabled"
        };
        let availability = if permissions.available {
            "available"
        } else {
            "unavailable"
        };
        let _ = writeln!(
            report,
            "Permissions: {mode}{}\nShell exec: {shell}; interpreter {} {availability}",
            if permissions.exists {
                ""
            } else {
                " (defaults)"
            },
            permissions.shell_interpreter
        );
    }
    if let Ok(env) = Dotenv::load() {
        let state = match ConfigView::Mcp.read() {
            Ok(None) => "not configured",
            Ok(Some(source)) if source.is_empty() => "not configured",
            Ok(Some(source)) => match McpRegistry::parse(&source, &env) {
                Ok(registry) if registry.enabled => {
                    let _ = writeln!(report, "MCP servers: {} configured", registry.servers.len());
                    "enabled"
                }
                Ok(_) => "disabled",
                Err(_) => "invalid",
            },
            Err(_) => "unavailable",
        };
        let _ = writeln!(report, "MCP config: {state}");
    }
    match harness(&project, Path::new(&configuration), &mut report) {
        Ok(()) => {}
        Err(code) => {
            let _ = writeln!(report, "Harness: unavailable ({code})");
        }
    }
    skills(&project, Path::new(&configuration), &mut report);
    Ok(report)
}

fn skills(project: &Path, config: &Path, report: &mut String) {
    let inspection =
        resolve_filesystem_skills(project, config, &ResolveFilesystemSkillsOptions::default());
    let shadowed = inspection
        .result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.kind == SkillDiagnosticKind::Shadowed)
        .count();
    let installed = match read_active_index(config) {
        Ok(index) => format!("{} installed", index.entries.len()),
        Err(_) => "installed count unavailable".into(),
    };
    let _ = writeln!(
        report,
        "Skills: {} valid, {} invalid, {shadowed} shadowed, {installed} (host, harness, user, project, installed)",
        inspection.result.skills.len(),
        inspection.result.invalid.len(),
    );
}

pub(super) fn run_json() -> Result<String, InspectError> {
    let configuration = user_directory().map_err(error)?;
    let config_path = Path::new(&configuration);
    let project = env::current_dir().map_err(|_| error("config.project_unavailable"))?;
    let validation = validate_configuration().map_err(config_error)?;

    let provider_json = match (ProviderRegistry::load(), Dotenv::load()) {
        (Ok(registry), Ok(env_file)) => match registry.select(
            Some(&registry.default_provider),
            Some(&registry.default_model),
        ) {
            Ok(selection) => {
                let profile = selection.profile;
                serde_json::json!({
                    "available": true,
                    "provider": printable(&profile.id),
                    "protocol": profile.protocol,
                    "model": printable(&selection.model.id),
                    "baseUrl": diagnostic_origin(selection.base_url),
                    "apiKeyAvailable": selection.credential(&env_file).is_some_and(|v| !v.is_empty()),
                    "tavilyAvailable": env_file.effective_value("TAVILY_API_KEY").is_some_and(|v| !v.is_empty()),
                    "proxy": provider_proxy_diagnostic(selection.base_url, &env_file),
                })
            }
            Err(_) => serde_json::json!({ "available": false }),
        },
        _ => serde_json::json!({ "available": false }),
    };

    let permissions_json = permission_settings().ok().map(|permissions| {
        serde_json::json!({
            "mode": permissions.mode,
            "exists": permissions.exists,
            "shellExec": permissions.shell_exec,
            "shellInterpreter": permissions.shell_interpreter,
            "shellAvailable": permissions.available,
        })
    });

    let harness_json = match bundled_root().and_then(|bundle| {
        let selected = load_selection(&project, config_path, &bundle)?;
        let stack = AssetStack::new(&selected, &project, config_path, &bundle);
        let layers = stack.layers()?;
        Ok((bundle, selected, layers))
    }) {
        Ok((bundle, selected, layers)) => serde_json::json!({
            "available": true,
            "selection": if selected.managed { "managed" } else { "bundled" },
            "packId": selected.identity.pack_id,
            "packVersion": selected.identity.pack_version,
            "manifestSha256": selected.identity.manifest_sha256,
            "bundledRoot": bundle.display().to_string(),
            "layers": layers.iter().map(|layer| serde_json::json!({
                "source": layer.source.label(),
                "directory": layer.directory.display().to_string(),
                "files": layer.files,
            })).collect::<Vec<_>>(),
        }),
        Err(code) => serde_json::json!({
            "available": false,
            "error": code,
        }),
    };

    let mcp_json = match Dotenv::load() {
        Ok(env_file) => match ConfigView::Mcp.read() {
            Ok(None) => serde_json::json!({ "status": "not configured", "serverCount": 0 }),
            Ok(Some(source)) if source.is_empty() => {
                serde_json::json!({ "status": "not configured", "serverCount": 0 })
            }
            Ok(Some(source)) => match McpRegistry::parse(&source, &env_file) {
                Ok(registry) if registry.enabled => serde_json::json!({
                    "status": "enabled",
                    "serverCount": registry.servers.len(),
                }),
                Ok(registry) => serde_json::json!({
                    "status": "disabled",
                    "serverCount": registry.servers.len(),
                }),
                Err(_) => serde_json::json!({ "status": "invalid" }),
            },
            Err(_) => serde_json::json!({ "status": "unavailable" }),
        },
        Err(_) => serde_json::json!({ "status": "unavailable" }),
    };

    let skill_inspection = resolve_filesystem_skills(
        &project,
        config_path,
        &ResolveFilesystemSkillsOptions::default(),
    );
    let shadowed = skill_inspection
        .result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.kind == SkillDiagnosticKind::Shadowed)
        .count();
    let installed_count = read_active_index(config_path)
        .ok()
        .map(|index| index.entries.len());

    let payload = serde_json::json!({
        "runtime": format!("Rust {}", env!("VESICLE_PRODUCT_VERSION")),
        "project": project.display().to_string(),
        "config": configuration,
        "validation": validation,
        "provider": provider_json,
        "permissions": permissions_json,
        "mcp": mcp_json,
        "harness": harness_json,
        "skills": {
            "valid": skill_inspection.result.skills.len(),
            "invalid": skill_inspection.result.invalid.len(),
            "shadowed": shadowed,
            "installed": installed_count,
        },
    });
    serde_json::to_string_pretty(&payload)
        .map(|json| format!("{json}\n"))
        .map_err(|_| error("doctor.output_failed"))
}

fn provider(report: &mut String) {
    let (Ok(registry), Ok(env)) = (ProviderRegistry::load(), Dotenv::load()) else {
        let _ = writeln!(report, "Provider: unavailable");
        return;
    };
    let selection = registry.select(
        Some(&registry.default_provider),
        Some(&registry.default_model),
    );
    let Ok(selection) = selection else {
        let _ = writeln!(report, "Provider: unavailable");
        return;
    };
    let profile = selection.profile;
    let _ = writeln!(
        report,
        "Provider: {}\nProtocol: {}\nModel: {}\nBase URL: {}",
        printable(&profile.id),
        profile.protocol,
        printable(&selection.model.id),
        diagnostic_origin(selection.base_url)
    );
    if profile.protocol == "openai-responses" {
        let _ = writeln!(
            report,
            "Responses profile: {}\nResponses transport: {}\nResponses remote compact: {}",
            profile.responses_profile.as_deref().unwrap_or("missing"),
            profile
                .responses_transport
                .as_deref()
                .unwrap_or("http (default)"),
            capability(&selection.model.capabilities, "remoteCompact", "enabled")
        );
    }
    let _ = writeln!(
        report,
        "Vision input: {}\nAPI key: {}\nTavily web tools: {}",
        capability(&selection.model.capabilities, "vision", "available"),
        presence(
            selection
                .credential(&env)
                .is_some_and(|value| !value.is_empty())
        ),
        presence(
            env.effective_value("TAVILY_API_KEY")
                .is_some_and(|value| !value.is_empty())
        )
    );
    let proxy = provider_proxy_diagnostic(selection.base_url, &env);
    let _ = writeln!(report, "Provider proxy: {proxy}");
}

fn presence(present: bool) -> &'static str {
    if present { "available" } else { "missing" }
}

fn capability<'a>(
    values: &std::collections::BTreeMap<String, bool>,
    name: &str,
    label: &'a str,
) -> &'a str {
    if values.get(name) == Some(&true) {
        label
    } else {
        "not declared"
    }
}

fn printable(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                '�'
            } else {
                character
            }
        })
        .collect()
}

fn harness(project: &Path, config: &Path, report: &mut String) -> Result<(), &'static str> {
    let bundle = bundled_root()?;
    let selected = load_selection(project, config, &bundle)?;
    let stack = AssetStack::new(&selected, project, config, &bundle);
    for layer in stack.layers()? {
        let count = layer
            .files
            .map_or_else(|| "missing".into(), |count| format!("{count} files"));
        let _ = writeln!(report, "Assets {}: {count}", layer.source.label());
    }
    let kind = if selected.managed {
        "managed"
    } else {
        "bundled"
    };
    let _ = writeln!(
        report,
        "Harness: {kind} {}@{}",
        selected.identity.pack_id, selected.identity.pack_version
    );
    Ok(())
}

pub(super) fn error(code: &'static str) -> InspectError {
    InspectError { code, line: None }
}

pub(super) fn config_error(error: ConfigError) -> InspectError {
    InspectError {
        code: error.code,
        line: error.line,
    }
}
