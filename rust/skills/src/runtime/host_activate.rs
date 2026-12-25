use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;
use vesicle_session::{SessionError, SessionStore, SnapshotOptions, load_session_snapshot};

use crate::{
    mutex::with_default_file_mutex,
    runtime::{
        activation::{ActivationRegistry, derive_session_activations},
        context::{
            SessionCatalogRegistry, eligible_catalog_hashes, load_persisted_catalog_snapshot,
            resolve_engine_eligible_catalog,
        },
        sources::ResolveFilesystemSkillsOptions,
        tools::{ActivationBlockStatus, format_skill_activation_block},
    },
    types::{SKILL_ACTIVATION_KIND, SkillDiagnostic, SkillResource, SkillResourceKind, SkillScope},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SkillActivationMode {
    #[default]
    Invoke,
    ContextOnly,
}

impl SkillActivationMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::ContextOnly => "context-only",
        }
    }
}

#[derive(Clone, Default)]
pub struct ActivateSkillForSessionOptions<'a> {
    pub engine_id: &'a str,
    pub mode: SkillActivationMode,
    pub parent_uuid: Option<Option<&'a str>>,
    pub context_window: Option<f64>,
    pub filesystem_options: ResolveFilesystemSkillsOptions<'a>,
}

#[derive(Clone, Debug)]
pub struct HostSkillActivation {
    pub name: String,
    pub scope: SkillScope,
    pub content_hash: String,
    pub already_active: bool,
    pub resources: Vec<SkillResource>,
    pub scripts: Vec<String>,
    pub diagnostics: Vec<SkillDiagnostic>,
    pub record_uuid: Option<String>,
}

/// Host-side Skill activation (`/skill` command path): resolves through the
/// session's frozen catalog, hydrates and prunes durable activations, deduplicates
/// by `(name, content_hash)`, and appends a `skill-activation` user record.
#[allow(clippy::too_many_arguments)]
pub fn activate_skill_for_session(
    project_root: &Path,
    user_config_dir: &Path,
    session_id: &str,
    name: &str,
    catalog_registry: &SessionCatalogRegistry,
    activation_registry: &ActivationRegistry,
    options: &ActivateSkillForSessionOptions<'_>,
) -> Result<HostSkillActivation, SessionError> {
    let persisted = load_persisted_catalog_snapshot(project_root, session_id)?;
    let frozen = catalog_registry.resolve_session_catalog(
        project_root,
        user_config_dir,
        options.engine_id,
        session_id,
        persisted.as_ref(),
        options.context_window,
        &options.filesystem_options,
    );
    let eligible = resolve_engine_eligible_catalog(&frozen, options.engine_id);
    let Some(skill) = eligible.by_name.get(name).filter(|s| s.parsed.is_ok()) else {
        let available = if eligible.by_name.is_empty() {
            "(none)".to_owned()
        } else {
            eligible
                .by_name
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(SessionError::new(
            "skills.unknown_skill",
            format!("Unknown skill \"{name}\". Available skills: {available}."),
        ));
    };

    let parsed = skill.parsed.ok().expect("validated skill");
    let scripts: Vec<String> = parsed
        .resources
        .iter()
        .filter(|resource| resource.kind == SkillResourceKind::Script)
        .map(|resource| resource.path.clone())
        .collect();

    let lock_path = project_root
        .join(".vesicle")
        .join("sessions")
        .join(format!("{session_id}.activation.lock"));

    with_default_file_mutex(
        &lock_path,
        "Session Skill activation is locked by another process; retry later.",
        || -> Result<HostSkillActivation, SessionLockError> {
            let fresh_records = match load_session_snapshot(
                project_root,
                session_id,
                SnapshotOptions {
                    synthesize_dangling_tool_results: false,
                    ..SnapshotOptions::default()
                },
            ) {
                Ok(snapshot) => snapshot["records"].as_array().cloned().unwrap_or_default(),
                Err(error) if error.code == "session.not_found" => Vec::new(),
                Err(error) => return Err(SessionLockError(error)),
            };
            activation_registry.hydrate(session_id, &derive_session_activations(&fresh_records));
            activation_registry.prune(session_id, &eligible_catalog_hashes(&eligible));

            if activation_registry.is_duplicate(session_id, &skill.name, &parsed.body_sha256) {
                return Ok(HostSkillActivation {
                    name: skill.name.clone(),
                    scope: skill.scope,
                    content_hash: parsed.body_sha256.clone(),
                    already_active: true,
                    resources: parsed.resources.clone(),
                    scripts,
                    diagnostics: parsed.diagnostics.clone(),
                    record_uuid: None,
                });
            }

            let store = match SessionStore::open(project_root, session_id) {
                Ok(store) => store,
                Err(error) if error.code == "session.not_found" => {
                    SessionStore::create(project_root, session_id).map_err(SessionLockError)?
                }
                Err(error) => return Err(SessionLockError(error)),
            };
            let record = json!({
                "role": "user",
                "content": format_skill_activation_block(skill, ActivationBlockStatus::Activated),
                "metadata": {
                    "kind": SKILL_ACTIVATION_KIND,
                    "name": skill.name,
                    "scope": skill.scope,
                    "contentHash": parsed.body_sha256,
                    "mode": options.mode.as_str(),
                    "scripts": scripts,
                },
            });
            let appended = match options.parent_uuid {
                Some(parent) => store.append_at_parent(parent, record),
                None => store.append(record),
            }
            .map_err(SessionLockError)?;
            activation_registry.record(session_id, &skill.name, &parsed.body_sha256);

            Ok(HostSkillActivation {
                name: skill.name.clone(),
                scope: skill.scope,
                content_hash: parsed.body_sha256.clone(),
                already_active: false,
                resources: parsed.resources.clone(),
                scripts,
                diagnostics: parsed.diagnostics.clone(),
                record_uuid: appended["uuid"].as_str().map(str::to_owned),
            })
        },
    )
    .map_err(|wrapped| wrapped.0)
}

struct SessionLockError(SessionError);

impl From<String> for SessionLockError {
    fn from(message: String) -> Self {
        Self(SessionError::new("session.lock_timeout", message))
    }
}
