use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{runtime::sources::ResolvedSkillCatalog, types::SkillScope};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillCatalogSnapshotEntry {
    pub name: String,
    pub scope: SkillScope,
    pub body_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillCatalogSnapshot {
    pub catalog_hash: String,
    pub entries: Vec<SkillCatalogSnapshotEntry>,
    pub omitted_count: usize,
    pub diagnostics_count: usize,
}

/// Project a resolved catalog into its bounded persisted snapshot shape.
pub fn snapshot_skill_catalog(resolved: &ResolvedSkillCatalog) -> SkillCatalogSnapshot {
    let mut entries = Vec::new();
    for entry in &resolved.catalog.entries {
        let Some(skill) = resolved.by_name.get(&entry.name) else {
            continue;
        };
        let Some(parsed) = skill.parsed.ok() else {
            continue;
        };
        entries.push(SkillCatalogSnapshotEntry {
            name: entry.name.clone(),
            scope: entry.scope,
            body_sha256: parsed.body_sha256.clone(),
        });
    }
    SkillCatalogSnapshot {
        catalog_hash: resolved.catalog.hash.clone(),
        entries,
        omitted_count: resolved.catalog.omitted.len(),
        diagnostics_count: resolved.catalog.diagnostics.len(),
    }
}

/// True when a snapshot carries anything worth persisting.
pub fn is_meaningful_skill_catalog_snapshot(snapshot: &SkillCatalogSnapshot) -> bool {
    !snapshot.entries.is_empty() || snapshot.diagnostics_count > 0
}

/// Defensively parse a persisted snapshot from session metadata JSON.
/// Returns `None` on any shape mismatch rather than failing session load.
pub fn parse_skill_catalog_snapshot(value: &Value) -> Option<SkillCatalogSnapshot> {
    let source = value.as_object()?;
    let catalog_hash = source
        .get("catalogHash")?
        .as_str()
        .filter(|value| !value.is_empty())?;
    let raw_entries = source.get("entries")?.as_array()?;
    let mut entries = Vec::with_capacity(raw_entries.len());
    for raw in raw_entries {
        let obj = raw.as_object()?;
        let name = obj
            .get("name")?
            .as_str()
            .filter(|value| !value.is_empty())?;
        let scope = SkillScope::parse(obj.get("scope")?.as_str()?)?;
        let body_sha256 = obj.get("bodySha256")?.as_str()?;
        if !is_sha256_hex(body_sha256) {
            return None;
        }
        entries.push(SkillCatalogSnapshotEntry {
            name: name.to_owned(),
            scope,
            body_sha256: body_sha256.to_owned(),
        });
    }
    let omitted_count = non_negative_usize(source.get("omittedCount")?)?;
    let diagnostics_count = non_negative_usize(source.get("diagnosticsCount")?)?;
    Some(SkillCatalogSnapshot {
        catalog_hash: catalog_hash.to_owned(),
        entries,
        omitted_count,
        diagnostics_count,
    })
}

fn non_negative_usize(value: &Value) -> Option<usize> {
    let n = value.as_u64()?;
    usize::try_from(n).ok()
}

pub(crate) fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
