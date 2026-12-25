use std::{collections::HashMap, sync::Mutex};

use crate::store::AgentStore;

/// Allocates parent-session-scoped short handles (`<profile>-<ordinal>`) atomically,
/// continuing from the highest persisted ordinal across restarts.
pub struct AgentHandleAllocator {
    store: AgentStore,
    next_ordinals: Mutex<HashMap<(String, String), u64>>,
}

impl AgentHandleAllocator {
    pub fn new(store: AgentStore) -> Self {
        Self {
            store,
            next_ordinals: Mutex::default(),
        }
    }

    pub fn allocate(&self, parent_session_id: &str, profile_id: &str) -> Result<String, String> {
        let key = (parent_session_id.to_owned(), profile_id.to_owned());
        let mut ordinals = self.next_ordinals.lock().expect("handle allocator lock");
        let ordinal = match ordinals.get(&key).copied() {
            Some(next) => next,
            None => self
                .store
                .next_handle_ordinal(parent_session_id, profile_id)?,
        };
        ordinals.insert(key, ordinal + 1);
        Ok(format!("{profile_id}-{ordinal}"))
    }
}
