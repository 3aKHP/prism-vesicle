use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vesicle_session::{SessionError, SessionStore, SnapshotOptions, load_session_snapshot};

use crate::{
    runtime::{
        activation::derive_session_activations,
        context::SessionCatalogRegistry,
        snapshot::{
            SkillCatalogSnapshot, is_meaningful_skill_catalog_snapshot,
            parse_skill_catalog_snapshot, snapshot_skill_catalog,
        },
        sources::{ResolveFilesystemSkillsOptions, ResolvedSkillCatalog, resolve_skill_catalog},
    },
    types::SKILL_CATALOG_RECORD_KIND,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum SkillCatalogDriftEvent {
    Removed {
        name: String,
    },
    #[serde(rename_all = "camelCase")]
    Changed {
        name: String,
        must_reactivate: bool,
    },
}

#[derive(Clone, Debug)]
pub struct SkillCatalogDrift {
    pub catalog: ResolvedSkillCatalog,
    pub snapshot: SkillCatalogSnapshot,
    pub events: Vec<SkillCatalogDriftEvent>,
    pub added: Vec<String>,
    pub reactivate: Vec<String>,
    pub persisted: bool,
}

#[derive(Clone, Debug)]
pub struct SessionSkillCatalogRefresh {
    pub drift: SkillCatalogDrift,
    pub appended: bool,
    pub unbudgeted: bool,
}

/// Pure diff between a session's persisted catalog snapshot and the current
/// installation. Reusable by advisory surfaces, migration preflight, and refresh.
#[allow(clippy::too_many_arguments)]
pub fn compute_skill_catalog_drift(
    project_root: &Path,
    user_config_dir: &Path,
    engine_id: &str,
    context_window: Option<f64>,
    persisted_snapshot: Option<&SkillCatalogSnapshot>,
    records: &[Value],
    options: &ResolveFilesystemSkillsOptions<'_>,
) -> SkillCatalogDrift {
    let catalog = resolve_skill_catalog(
        project_root,
        user_config_dir,
        engine_id,
        context_window,
        options,
    );
    let snapshot = snapshot_skill_catalog(&catalog);
    let fresh_by_name: BTreeMap<&str, &str> = snapshot
        .entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.body_sha256.as_str()))
        .collect();

    let stale_activation_names: BTreeSet<String> = derive_session_activations(records)
        .into_iter()
        .filter(|activation| {
            fresh_by_name.get(activation.name.as_str()).copied()
                != Some(activation.content_hash.as_str())
        })
        .map(|activation| activation.name)
        .collect();

    let persisted_entries = persisted_snapshot
        .map(|s| s.entries.as_slice())
        .unwrap_or(&[]);
    let persisted_names: BTreeSet<&str> = persisted_entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();

    let added: Vec<String> = snapshot
        .entries
        .iter()
        .filter(|entry| !persisted_names.contains(entry.name.as_str()))
        .map(|entry| entry.name.clone())
        .collect();

    let mut events = Vec::new();
    for entry in persisted_entries {
        match fresh_by_name.get(entry.name.as_str()) {
            None => events.push(SkillCatalogDriftEvent::Removed {
                name: entry.name.clone(),
            }),
            Some(&fresh_hash) if fresh_hash != entry.body_sha256 => {
                events.push(SkillCatalogDriftEvent::Changed {
                    name: entry.name.clone(),
                    must_reactivate: stale_activation_names.contains(&entry.name),
                });
            }
            _ => {}
        }
    }

    let reactivate: Vec<String> = stale_activation_names
        .into_iter()
        .filter(|name| fresh_by_name.contains_key(name.as_str()))
        .collect();

    SkillCatalogDrift {
        catalog,
        snapshot,
        events,
        added,
        reactivate,
        persisted: persisted_snapshot.is_some(),
    }
}

/// Explicit non-migration catalog re-freeze (`/skill refresh`): appends a
/// `skill-catalog` system record with latest-wins `metadata.skills` and drops
/// the in-process freeze. Idempotent no-op when nothing drifted.
pub fn refresh_session_skill_catalog(
    project_root: &Path,
    user_config_dir: &Path,
    session_id: &str,
    context_window: Option<f64>,
    catalog_registry: &SessionCatalogRegistry,
    options: &ResolveFilesystemSkillsOptions<'_>,
) -> Result<SessionSkillCatalogRefresh, SessionError> {
    let snapshot = load_session_snapshot(
        project_root,
        session_id,
        SnapshotOptions {
            synthesize_dangling_tool_results: false,
            ..SnapshotOptions::default()
        },
    )?;
    let engine = snapshot["engine"].as_str().unwrap_or("etl");
    let persisted = snapshot
        .get("skillCatalogSnapshot")
        .and_then(parse_skill_catalog_snapshot);
    let records = snapshot["records"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);

    let drift = compute_skill_catalog_drift(
        project_root,
        user_config_dir,
        engine,
        context_window,
        persisted.as_ref(),
        records,
        options,
    );

    let should_append = !drift.events.is_empty()
        || !drift.added.is_empty()
        || (!drift.persisted && is_meaningful_skill_catalog_snapshot(&drift.snapshot));

    let unbudgeted = context_window.is_none();
    if !should_append {
        return Ok(SessionSkillCatalogRefresh {
            drift,
            appended: false,
            unbudgeted,
        });
    }

    let store = SessionStore::open(project_root, session_id)?;
    store.append(json!({
        "role": "system",
        "content": "Skill catalog re-frozen at the current installation content.",
        "metadata": {
            "kind": SKILL_CATALOG_RECORD_KIND,
            "skills": drift.snapshot,
        },
    }))?;
    catalog_registry.clear(session_id);

    Ok(SessionSkillCatalogRefresh {
        drift,
        appended: true,
        unbudgeted,
    })
}
