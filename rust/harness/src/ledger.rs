use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::{AgentProfile, EngineProfile, Inventory, UniqueMap, profile::ENGINES};

const LEDGER_PATH: &str = "assets/prompt-context-ledger.json";
const WORKFLOW_AGENTS: [&str; 3] = ["chapter-reviewer", "continuity-editor", "scene-writer"];
const INVALID: &str = "harness.invalid_prompt_ledger";
pub(super) const LEDGER_PROTOCOL: &str = "v10.1-prompt-assembly";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    schema: String,
    measurement: Measurement,
    engines: UniqueMap<LedgerEntry>,
    agents: UniqueMap<LedgerEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Measurement {
    scope: String,
    excludes: [String; 2],
    enforcement: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LedgerEntry {
    budget_characters: usize,
    used_characters: usize,
    remaining_characters: usize,
    used_bytes: usize,
    sections: Vec<Section>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    path: String,
    characters: usize,
    bytes: usize,
}

pub(super) fn verified_ledger(
    inventory: &Inventory,
    external: &BTreeMap<String, Vec<u8>>,
    engines: &BTreeMap<String, EngineProfile>,
    agents: &BTreeMap<String, AgentProfile>,
) -> Result<(), &'static str> {
    let source = inventory.asset(LEDGER_PATH).ok_or(INVALID)?;
    require_objects(source)?;
    let ledger: Ledger = serde_json::from_slice(source).map_err(|_| INVALID)?;
    if ledger.schema != "prism-static-prompt-asset-ledger/v1"
        || ledger.measurement.scope != "raw-static-harness-prompt-assets"
        || ledger.measurement.enforcement != "static-asset-limit"
        || ledger.measurement.excludes
            != ["runtime-injected system content", "conversation history"]
        || ledger.engines.len() != ENGINES.len()
        || ledger.agents.len() != WORKFLOW_AGENTS.len()
        || agents.len() != WORKFLOW_AGENTS.len()
    {
        return Err(INVALID);
    }
    let engine_entries = ENGINES.into_iter().map(|id| -> Result<_, &'static str> {
        Ok((
            ledger.engines.get(id).ok_or(INVALID)?,
            &engines.get(id).ok_or(INVALID)?.system_prompt,
        ))
    });
    let agent_entries = WORKFLOW_AGENTS.into_iter().map(|id| {
        Ok((
            ledger.agents.get(id).ok_or(INVALID)?,
            &agents.get(id).ok_or(INVALID)?.system_prompt,
        ))
    });
    let mut shared_budget = None;
    let mut measured = BTreeMap::new();
    for entry in engine_entries.chain(agent_entries) {
        let (entry, paths) = entry?;
        if entry.sections.len() != paths.len()
            || entry.budget_characters == 0
            || entry.budget_characters > 9_007_199_254_740_991_u64 as usize
            || entry.budget_characters.checked_sub(entry.used_characters)
                != Some(entry.remaining_characters)
            || shared_budget.is_some_and(|budget| budget != entry.budget_characters)
        {
            return Err(INVALID);
        }
        shared_budget = Some(entry.budget_characters);
        let mut used = (0_usize, 0_usize);
        for (section, path) in entry.sections.iter().zip(paths) {
            if &section.path != path {
                return Err(INVALID);
            }
            let (characters, bytes) = match measured.get(path.as_str()) {
                Some(counts) => *counts,
                None => {
                    let content = inventory
                        .asset(path)
                        .or_else(|| external.get(path).map(Vec::as_slice))
                        .ok_or(INVALID)?;
                    let text = std::str::from_utf8(content).map_err(|_| INVALID)?;
                    let counts = (text.chars().count(), text.len());
                    measured.insert(path.as_str(), counts);
                    counts
                }
            };
            if section.characters != characters || section.bytes != bytes {
                return Err(INVALID);
            }
            used.0 = used.0.checked_add(characters).ok_or(INVALID)?;
            used.1 = used.1.checked_add(bytes).ok_or(INVALID)?;
        }
        if used != (entry.used_characters, entry.used_bytes) {
            return Err(INVALID);
        }
    }
    Ok(())
}

fn require_objects(source: &[u8]) -> Result<(), &'static str> {
    let value: Value = serde_json::from_slice(source).map_err(|_| INVALID)?;
    if !value.is_object() || !value["measurement"].is_object() {
        return Err(INVALID);
    }
    for group in ["engines", "agents"] {
        let entries = value[group].as_object().ok_or(INVALID)?;
        for entry in entries.values() {
            if !entry.is_object()
                || !entry["sections"]
                    .as_array()
                    .is_some_and(|parts| parts.iter().all(Value::is_object))
            {
                return Err(INVALID);
            }
        }
    }
    Ok(())
}
