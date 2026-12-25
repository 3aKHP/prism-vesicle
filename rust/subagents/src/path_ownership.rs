use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Mutex,
};

struct OwnedEntry {
    owner_id: String,
    display_path: String,
}

#[derive(Default)]
struct State {
    owners: BTreeMap<String, OwnedEntry>,
    paths_by_owner: HashMap<String, BTreeSet<String>>,
    owner_labels: HashMap<String, String>,
}

/// Detects overlapping concurrent write claims across parallel SubAgents and the
/// parent Engine. Normalizes separators, `./`, repeated slashes, and trailing
/// slashes (plus case-insensitive comparison on Windows) and never exposes
/// internal `runId` values in conflict errors.
#[derive(Default)]
pub struct PathOwnershipTable {
    case_insensitive: bool,
    state: Mutex<State>,
}

impl PathOwnershipTable {
    pub fn new() -> Self {
        Self::with_case_sensitivity(cfg!(windows))
    }

    /// Construct a table with explicit case-sensitivity (used to test Windows
    /// case-insensitive overlap semantics deterministically on all platforms).
    pub fn with_case_sensitivity(case_insensitive: bool) -> Self {
        Self {
            case_insensitive,
            state: Mutex::default(),
        }
    }

    pub fn claim(&self, owner_id: &str, owner_label: &str, paths: &[String]) -> Result<(), String> {
        let mut normalized: BTreeMap<String, String> = BTreeMap::new();
        for raw in paths {
            let display = normalize_path(raw);
            if display.is_empty() {
                continue;
            }
            let key = if self.case_insensitive {
                display.to_ascii_lowercase()
            } else {
                display.clone()
            };
            normalized.entry(key).or_insert(display);
        }
        if normalized.is_empty() {
            return Ok(());
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (req_key, req_display) in &normalized {
            for (owned_key, owned) in &state.owners {
                if owned.owner_id != owner_id && paths_overlap(req_key, owned_key) {
                    let label = state
                        .owner_labels
                        .get(&owned.owner_id)
                        .map(String::as_str)
                        .unwrap_or("another SubAgent");
                    return Err(format!(
                        "Concurrent Agent write conflict on \"{req_display}\"; overlapping path \"{}\" is owned by {label}.",
                        owned.display_path
                    ));
                }
            }
        }

        state
            .owner_labels
            .entry(owner_id.to_owned())
            .or_insert_with(|| owner_label.to_owned());
        for (key, display_path) in normalized {
            state
                .paths_by_owner
                .entry(owner_id.to_owned())
                .or_default()
                .insert(key.clone());
            state.owners.insert(
                key,
                OwnedEntry {
                    owner_id: owner_id.to_owned(),
                    display_path,
                },
            );
        }
        Ok(())
    }

    pub fn release(&self, owner_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(owned) = state.paths_by_owner.remove(owner_id) else {
            return;
        };
        for key in owned {
            if state
                .owners
                .get(&key)
                .is_some_and(|entry| entry.owner_id == owner_id)
            {
                state.owners.remove(&key);
            }
        }
        state.owner_labels.remove(owner_id);
    }
}

fn normalize_path(raw: &str) -> String {
    let slash = raw.replace('\\', "/");
    let mut collapsed = String::with_capacity(slash.len());
    let mut prev_slash = false;
    for ch in slash.chars() {
        if ch == '/' {
            if !prev_slash {
                collapsed.push('/');
            }
            prev_slash = true;
        } else {
            collapsed.push(ch);
            prev_slash = false;
        }
    }
    let mut view = collapsed.as_str();
    while let Some(rest) = view.strip_prefix("./") {
        view = rest;
    }
    view.trim_end_matches('/').to_owned()
}

fn paths_overlap(left: &str, right: &str) -> bool {
    left == right
        || left
            .strip_prefix(right)
            .is_some_and(|rest| rest.starts_with('/'))
        || right
            .strip_prefix(left)
            .is_some_and(|rest| rest.starts_with('/'))
}
