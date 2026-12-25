use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Mutex,
};

#[derive(Default)]
struct State {
    owners: BTreeMap<String, String>,
    paths_by_owner: HashMap<String, BTreeSet<String>>,
    owner_labels: HashMap<String, String>,
}

/// Detects overlapping concurrent write claims across parallel SubAgents and the
/// parent Engine. Never exposes internal `runId` values in conflict errors.
#[derive(Default)]
pub struct PathOwnershipTable {
    state: Mutex<State>,
}

impl PathOwnershipTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn claim(&self, owner_id: &str, owner_label: &str, paths: &[String]) -> Result<(), String> {
        let unique: BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        if unique.is_empty() {
            return Ok(());
        }
        let mut state = self.state.lock().expect("path ownership lock");
        for requested in &unique {
            for (owned_path, owner) in &state.owners {
                if owner != owner_id && paths_overlap(requested, owned_path) {
                    let label = state
                        .owner_labels
                        .get(owner)
                        .map(String::as_str)
                        .unwrap_or("another SubAgent");
                    return Err(format!(
                        "Concurrent Agent write conflict on \"{requested}\"; overlapping path \"{owned_path}\" is owned by {label}."
                    ));
                }
            }
        }
        state
            .owner_labels
            .entry(owner_id.to_owned())
            .or_insert_with(|| owner_label.to_owned());
        let owned = state.paths_by_owner.entry(owner_id.to_owned()).or_default();
        for path in unique {
            owned.insert(path.to_owned());
        }
        for path in paths {
            state.owners.insert(path.clone(), owner_id.to_owned());
        }
        Ok(())
    }

    pub fn release(&self, owner_id: &str) {
        let mut state = self.state.lock().expect("path ownership lock");
        let Some(owned) = state.paths_by_owner.remove(owner_id) else {
            return;
        };
        for path in owned {
            if state.owners.get(&path).map(String::as_str) == Some(owner_id) {
                state.owners.remove(&path);
            }
        }
        state.owner_labels.remove(owner_id);
    }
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
