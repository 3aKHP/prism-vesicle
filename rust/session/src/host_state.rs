use serde_json::{Value, json};

use crate::{
    InspectError, SessionError,
    fields::{integer, pick},
    identity,
};

/// Effective identity and optional frozen catalog follow the physical stream,
/// independent of the selected conversation head. No installed assets or Skill
/// bodies are loaded or activated by this projection.
pub(super) fn project(records: &[Value], mut state: Value) -> Result<Value, InspectError> {
    let mut first_system = true;
    for record in records {
        let metadata = &record["metadata"];
        if record["role"] == "system" && first_system {
            first_system = false;
            if let Some(harness) = metadata.get("harness") {
                identity::validate(harness)?;
                state["harness"] = harness.clone();
            }
        }
        if record["role"] == "system" && metadata["kind"] == "session-migration" {
            // Validate the whole required envelope before rebinding any state.
            // The caller emits nothing until every physical record is valid.
            let target = identity::validate_migration(&metadata["migration"])
                .map_err(|_| InspectError::new("session.invalid_migration"))?;
            state["harness"] = target.clone();
        }
        if let Some(snapshot) = skill_snapshot(&metadata["skills"]) {
            state["skillCatalogSnapshot"] = snapshot;
        }
    }
    Ok(state)
}

// Optional snapshot mismatches are ignored exactly as in the TS parser. A
// later malformed snapshot must not erase the last valid catalog identity.
fn skill_snapshot(value: &Value) -> Option<Value> {
    let source = value.as_object()?;
    let hash = source
        .get("catalogHash")?
        .as_str()
        .filter(|value| !value.is_empty())?;
    if !integer(&source["omittedCount"], 0.0) || !integer(&source["diagnosticsCount"], 0.0) {
        return None;
    }
    let mut entries = Vec::new();
    for entry in source.get("entries")?.as_array()? {
        let name = entry
            .get("name")?
            .as_str()
            .filter(|value| !value.is_empty())?;
        let scope = entry.get("scope")?.as_str()?;
        if !["harness", "user", "host", "project", "installed"].contains(&scope)
            || !identity::hash(&entry["bodySha256"])
        {
            return None;
        }
        entries.push(json!({"name": name, "scope": scope, "bodySha256": entry["bodySha256"]}));
    }
    Some(
        json!({"catalogHash": hash, "entries": entries, "omittedCount": source["omittedCount"], "diagnosticsCount": source["diagnosticsCount"]}),
    )
}

/// The full snapshot gets the header identity from its selected branch. Only
/// migration records can override that identity across branches.
pub(crate) fn project_full(records: &[Value]) -> Result<Value, SessionError> {
    let mut state = crate::preferences::project(records);
    for record in records {
        let metadata = &record["metadata"];
        if let Some(snapshot) = skill_snapshot(&metadata["skills"]) {
            state["skillCatalogSnapshot"] = snapshot;
        }
        if metadata["kind"] == "session-migration" {
            let migration = &metadata["migration"];
            let target = identity::validate_migration(migration)
                .map_err(|message| SessionError::new("session.invalid_migration", message))?;
            let normalized = json!({
                "migratedAt": migration["migratedAt"], "from": migration["from"], "to": target,
                "archivePath": migration["archivePath"],
                "preflight": pick(&migration["preflight"], &["verdict", "warningCount", "layers"])
            });
            state["lastMigration"] = normalized;
            if record["role"] == "system" {
                state["harness"] = target.clone();
            }
        }
    }
    Ok(state)
}
