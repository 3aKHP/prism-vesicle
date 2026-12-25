use std::{
    collections::{BTreeMap, HashMap},
    sync::RwLock,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vesicle_session::COMPACT_CHECKPOINT_KIND;

use crate::{
    runtime::snapshot::is_sha256_hex,
    types::{SKILL_ACTIVATION_KIND, SKILL_CONTEXT_LOST_KIND, SKILL_REATTACH_KIND},
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivatedSkillEntry {
    pub name: String,
    pub content_hash: String,
}

/// Thread-safe per-session Skill activation registry.
///
/// Activation identity is `(session_id, name, content_hash)`: reactivating the
/// same Skill at the same content hash deduplicates the injected body, while a
/// changed content hash is a fresh activation.
#[derive(Debug, Default)]
pub struct ActivationRegistry {
    by_session: RwLock<HashMap<String, BTreeMap<String, String>>>,
}

impl ActivationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, session_id: &str, name: &str) -> Option<ActivatedSkillEntry> {
        let guard = self.by_session.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .and_then(|session| session.get(name))
            .map(|content_hash| ActivatedSkillEntry {
                name: name.to_owned(),
                content_hash: content_hash.clone(),
            })
    }

    pub fn record(&self, session_id: &str, name: &str, content_hash: &str) {
        let mut guard = self.by_session.write().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(session_id.to_owned())
            .or_default()
            .insert(name.to_owned(), content_hash.to_owned());
    }

    pub fn is_duplicate(&self, session_id: &str, name: &str, content_hash: &str) -> bool {
        let guard = self.by_session.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .and_then(|session| session.get(name))
            .is_some_and(|existing| existing == content_hash)
    }

    pub fn clear(&self, session_id: &str) {
        let mut guard = self.by_session.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(session_id);
    }

    /// Re-seed the registry from persisted activation records (resume/rewind).
    pub fn hydrate(&self, session_id: &str, entries: &[ActivatedSkillEntry]) {
        let mut session = BTreeMap::new();
        for entry in entries {
            session.insert(entry.name.clone(), entry.content_hash.clone());
        }
        let mut guard = self.by_session.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(session_id.to_owned(), session);
    }

    /// Drop every activation that the engine-eligible catalog no longer serves
    /// at the recorded content hash (engine switch / catalog re-freeze).
    pub fn prune(&self, session_id: &str, eligible_hashes: &BTreeMap<String, String>) {
        let mut guard = self.by_session.write().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.get_mut(session_id) else {
            return;
        };
        session.retain(|name, content_hash| {
            eligible_hashes
                .get(name)
                .is_some_and(|expected| expected == content_hash)
        });
    }

    /// Remove specific activations (e.g. Skills whose context compaction lost).
    pub fn remove(&self, session_id: &str, names: &[String]) {
        let mut guard = self.by_session.write().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.get_mut(session_id) else {
            return;
        };
        for name in names {
            session.remove(name);
        }
    }

    /// List all currently active entries for a session.
    pub fn list(&self, session_id: &str) -> Vec<ActivatedSkillEntry> {
        let guard = self.by_session.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(session_id)
            .map(|session| {
                session
                    .iter()
                    .map(|(name, content_hash)| ActivatedSkillEntry {
                        name: name.clone(),
                        content_hash: content_hash.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Derive the durable Skill activation set from session records.
///
/// Mirrors `src/core/skills/activation-derivation.ts`:
/// - latest `compact-checkpoint-v1` resets activations to its `skill-activation-reattach` messages;
/// - subsequent `tool` records with `metadata.skillEvent.kind == "skill_activation"` and
///   `user` records with `metadata.kind == "skill-activation"` add/update entries (preserving insertion order);
/// - `system` records with `metadata.kind == "skill-context-lost"` remove lost names.
pub fn derive_session_activations(records: &[Value]) -> Vec<ActivatedSkillEntry> {
    let mut ordered: Vec<(String, String)> = Vec::new();
    let mut start_index = 0;

    for (index, record) in records.iter().enumerate() {
        let metadata = &record["metadata"];
        if record["role"] != "system" || metadata["kind"] != COMPACT_CHECKPOINT_KIND {
            continue;
        }
        ordered.clear();
        if let Some(messages) = metadata["checkpoint"]["replacementMessages"].as_array() {
            for message in messages {
                if message["kind"] != SKILL_REATTACH_KIND {
                    continue;
                }
                if let Some(content) = message["content"].as_str()
                    && let Some((name, hash)) = extract_reattach_marker(content)
                {
                    upsert_ordered(&mut ordered, name.to_owned(), hash.to_owned());
                }
            }
        }
        start_index = index + 1;
    }

    for record in &records[start_index..] {
        let metadata = &record["metadata"];
        if record["role"] == "tool" {
            let event = &metadata["skillEvent"];
            if event["kind"] == "skill_activation"
                && let (Some(name), Some(content_hash)) =
                    (event["name"].as_str(), event["contentHash"].as_str())
            {
                upsert_ordered(&mut ordered, name.to_owned(), content_hash.to_owned());
            }
            continue;
        }
        if record["role"] == "user" && metadata["kind"] == SKILL_ACTIVATION_KIND {
            if let (Some(name), Some(content_hash)) =
                (metadata["name"].as_str(), metadata["contentHash"].as_str())
            {
                upsert_ordered(&mut ordered, name.to_owned(), content_hash.to_owned());
            }
            continue;
        }
        if record["role"] == "system"
            && metadata["kind"] == SKILL_CONTEXT_LOST_KIND
            && let Some(skills) = metadata["skills"].as_array()
        {
            for entry in skills {
                if let Some(name) = entry["name"].as_str() {
                    ordered.retain(|(existing, _)| existing != name);
                }
            }
        }
    }

    ordered
        .into_iter()
        .map(|(name, content_hash)| ActivatedSkillEntry { name, content_hash })
        .collect()
}

fn upsert_ordered(list: &mut Vec<(String, String)>, name: String, content_hash: String) {
    if let Some((_, existing_hash)) = list.iter_mut().find(|(existing, _)| existing == &name) {
        *existing_hash = content_hash;
    } else {
        list.push((name, content_hash));
    }
}

fn extract_reattach_marker(content: &str) -> Option<(&str, &str)> {
    content
        .split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .find_map(|line| {
            let inner = line
                .strip_prefix("[skill_activation name=\"")?
                .strip_suffix("\" status=\"reattached\"]")?;
            let (name, rest) = inner.split_once("\" scope=\"")?;
            let (scope, hash) = rest.split_once("\" hash=\"")?;
            (!name.is_empty() && !name.contains('"') && !scope.contains('"') && is_sha256_hex(hash))
                .then_some((name, hash))
        })
}
