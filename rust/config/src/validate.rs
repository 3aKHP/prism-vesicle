use std::path::Path;

use serde::Serialize;

use crate::{ConfigError, ConfigView, Dotenv, McpRegistry, ProviderRegistry, flat, user_directory};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationReport {
    pub ok: bool,
    pub config_dir: String,
    pub results: Vec<ValidationResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_count: Option<usize>,
}

#[derive(Serialize)]
pub struct ValidationResult {
    pub file: &'static str,
    pub ok: bool,
    pub detail: String,
}

pub fn validate_configuration() -> Result<ValidationReport, ConfigError> {
    use ConfigView::*;

    let config_dir = user_directory()?;
    let env_source = load(Env);
    let environment = env_source
        .as_ref()
        .map_err(|error| *error)
        .and_then(|source| Dotenv::parse(source.as_deref().unwrap_or_default()));
    let mut results = Vec::new();
    for view in [
        Providers,
        Env,
        Permissions,
        Mcp,
        Quality,
        Settings,
        Preferences,
    ] {
        let detail = match view {
            Providers => load(view).and_then(|source| {
                let source = source
                    .filter(|source| !source.is_empty())
                    .ok_or("config.providers_missing")?;
                environment.as_ref().map_err(|error| *error)?;
                let registry = ProviderRegistry::parse(&source)?;
                Ok(format!(
                    "{} provider(s), default: {}/{}",
                    registry.providers.len(),
                    registry.default_provider,
                    registry.default_model
                ))
            }),
            Env => environment.as_ref().map_err(|error| *error).map(|values| {
                if matches!(env_source, Ok(Some(_))) {
                    format!("{} variable(s) defined", values.count())
                } else {
                    "not configured".into()
                }
            }),
            Permissions => fallback(
                load(view),
                "not configured (using defaults)",
                flat::permissions,
            ),
            Mcp => environment
                .as_ref()
                .map_err(|error| *error)
                .and_then(|environment| {
                    fallback(
                        load(view).map(|value| value.filter(|text| !text.is_empty())),
                        "not configured",
                        |source| {
                            let registry = McpRegistry::parse(source, environment)?;
                            Ok(format!("{} server(s)", registry.servers.len()))
                        },
                    )
                }),
            Quality => fallback(load(view), "not configured (mode=off)", flat::quality),
            Settings => fallback(
                load(view),
                "not configured (sessionTitle=auto)",
                flat::settings,
            ),
            Preferences => fallback(load(view), "not configured", flat::preferences),
        };
        let ok = detail.is_ok();
        let detail = detail.unwrap_or_else(|error| {
            error.line.map_or_else(
                || error.code.to_owned(),
                |line| format!("{} on line {line}", error.code),
            )
        });
        results.push(ValidationResult {
            file: view.label(),
            ok,
            detail,
        });
    }
    let failed = results.iter().filter(|result| !result.ok).count();
    Ok(ValidationReport {
        ok: failed == 0,
        config_dir,
        results,
        failed_count: (failed != 0).then_some(failed),
    })
}

fn load(view: ConfigView) -> Result<Option<String>, ConfigError> {
    view.read_at(Path::new(&view.path()?))
}

fn fallback(
    source: Result<Option<String>, ConfigError>,
    absent: &str,
    validate: impl FnOnce(&str) -> Result<String, ConfigError>,
) -> Result<String, ConfigError> {
    match source? {
        Some(source) => validate(&source),
        None => Ok(absent.into()),
    }
}
