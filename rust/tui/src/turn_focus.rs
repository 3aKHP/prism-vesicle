//! Transcript-wide turn-focus cursor (`Alt+↑/↓`) and candidate-switch guidance
//! (`Alt+←/→`), keyed on durable session `recordUuid` anchors.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use vesicle_session::{
    SessionError, SnapshotHead, active_session_branch, is_authored_prompt, segment_session,
};

/// Durable display anchor for one completed authored turn on the active branch.
///
/// Synthetic streaming messages that have not yet been persisted as session
/// records have no durable record uuid and are never included as anchors.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnAnchor {
    /// Authored user prompt uuid opening the turn (also its fork point).
    pub fork_uuid: String,
    /// Display id of the user prompt message (durable record uuid).
    pub user_message_id: String,
    /// Display id of the turn's final assistant reply, when present.
    pub assistant_message_id: Option<String>,
    /// True when at least two candidate subtrees hang off `fork_uuid` in the
    /// full physical session record tree.
    pub has_candidates: bool,
}

/// Vertical navigation direction for `Alt+↑/↓`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusDirection {
    Up,
    Down,
}

/// Horizontal navigation direction for `Alt+←/→`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateDirection {
    Previous,
    Next,
}

/// Outcome of handling `Alt+←/→`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CandidateSwitchOutcome {
    /// Inline candidate switcher is armed; cycle candidate in `direction`.
    CycleInline(CandidateDirection),
    /// Inline switcher is not armed; never silently swallow the key — surface
    /// shortcut-first guidance pointing to `Ctrl+B` or `Ctrl+R`.
    RejectedGuidance {
        message: &'static str,
        /// True when identical to the immediately preceding guidance notice,
        /// allowing callers to avoid spamming duplicate transcript notices.
        duplicate_of_previous: bool,
    },
}

/// Compute turn anchors for the active branch while evaluating candidate
/// awareness against the FULL physical record list (since branch projection
/// hides sibling candidate branches).
pub fn turn_anchors_from_records(records: &[Value]) -> Result<Vec<TurnAnchor>, SessionError> {
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let branch_refs = active_session_branch(records, SnapshotHead::Latest)?;
    let branch: Vec<Value> = branch_refs.into_iter().cloned().collect();
    let segmented = segment_session(&branch);
    let children = build_children_index(records);

    let mut anchors = Vec::new();
    for turn in &segmented.turns {
        let Some(authored) = turn
            .records
            .iter()
            .find(|record| is_authored_prompt(record))
        else {
            continue;
        };
        let Some(fork_uuid) = authored["uuid"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let assistant_message_id = turn
            .records
            .iter()
            .rev()
            .find(|record| record["role"].as_str() == Some("assistant"))
            .and_then(|record| record["uuid"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let has_candidates = candidate_subtree_root_count(&children, fork_uuid) >= 2;
        anchors.push(TurnAnchor {
            fork_uuid: fork_uuid.to_owned(),
            user_message_id: fork_uuid.to_owned(),
            assistant_message_id,
            has_candidates,
        });
    }
    Ok(anchors)
}

fn build_children_index<'a>(records: &'a [Value]) -> HashMap<&'a str, Vec<&'a Value>> {
    let mut index: HashMap<&'a str, Vec<&'a Value>> = HashMap::new();
    for record in records {
        if let Some(parent) = record["parentUuid"].as_str() {
            index.entry(parent).or_default().push(record);
        }
    }
    index
}

fn is_content_record(record: &Value) -> bool {
    record["role"].as_str().is_some_and(|role| role != "system")
}

/// Count direct content candidate roots hanging off `fork_point_uuid`, walking
/// through non-content `system` chains (e.g. bootstrap snapshots or selection
/// markers) while protecting against cycles.
///
/// Mirrors `candidateSubtreeRoots` / `collectChainRoots` in
/// `src/core/session/selection.ts`: once a system node has direct content
/// children, count those content children and stop descending that node's
/// non-content siblings.
fn candidate_subtree_root_count(
    children: &HashMap<&str, Vec<&Value>>,
    fork_point_uuid: &str,
) -> usize {
    let mut count = 0usize;
    let mut visited = HashSet::new();
    let Some(direct_children) = children.get(fork_point_uuid) else {
        return 0;
    };

    for &child in direct_children {
        let Some(uuid) = child["uuid"].as_str() else {
            continue;
        };
        if !visited.insert(uuid) {
            continue;
        }
        if is_content_record(child) {
            count += 1;
            continue;
        }
        // System chain below fork_point_uuid: collect first content layer only.
        let mut stack = vec![uuid];
        while let Some(sys_uuid) = stack.pop() {
            let Some(next_children) = children.get(sys_uuid) else {
                continue;
            };
            let mut content_here = 0usize;
            for &candidate in next_children {
                if is_content_record(candidate)
                    && let Some(cuuid) = candidate["uuid"].as_str()
                    && visited.insert(cuuid)
                {
                    content_here += 1;
                }
            }
            if content_here > 0 {
                count += content_here;
                continue;
            }
            for &candidate in next_children.iter().rev() {
                if !is_content_record(candidate)
                    && let Some(cuuid) = candidate["uuid"].as_str()
                    && visited.insert(cuuid)
                {
                    stack.push(cuuid);
                }
            }
        }
    }
    count
}

/// Transcript-wide turn-focus cursor state machine.
#[derive(Clone, Debug, Default)]
pub struct TurnFocusCursor {
    anchors: Vec<TurnAnchor>,
    focused_turn: Option<String>,
    last_guidance: Option<&'static str>,
}

impl TurnFocusCursor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn anchors(&self) -> &[TurnAnchor] {
        &self.anchors
    }

    pub fn focused_turn(&self) -> Option<&str> {
        self.focused_turn.as_deref()
    }

    pub fn set_focused_turn(&mut self, fork_uuid: Option<String>) {
        self.focused_turn = fork_uuid;
        self.last_guidance = None;
    }

    pub fn clear(&mut self) {
        self.anchors.clear();
        self.focused_turn = None;
        self.last_guidance = None;
    }

    /// Replace anchors from a durable refresh, preserving `focused_turn` across
    /// reloads and candidate switches as long as its fork uuid still exists.
    pub fn sync_anchors(&mut self, anchors: Vec<TurnAnchor>) {
        self.anchors = anchors;
        if let Some(focused) = self.focused_turn.as_deref()
            && !self
                .anchors
                .iter()
                .any(|anchor| anchor.fork_uuid == focused)
        {
            self.focused_turn = None;
        }
    }

    /// Recompute anchors directly from durable session records.
    pub fn refresh_from_records(&mut self, records: &[Value]) -> Result<(), SessionError> {
        let anchors = turn_anchors_from_records(records)?;
        self.sync_anchors(anchors);
        Ok(())
    }

    pub fn focused_anchor(&self) -> Option<&TurnAnchor> {
        let fork = self.focused_turn.as_deref()?;
        self.anchors.iter().find(|anchor| anchor.fork_uuid == fork)
    }

    /// Durable display ids highlighted in brand accent (user prompt + final reply).
    pub fn focused_message_ids(&self) -> Vec<&str> {
        let Some(anchor) = self.focused_anchor() else {
            return Vec::new();
        };
        let mut ids = Vec::with_capacity(2);
        ids.push(anchor.user_message_id.as_str());
        if let Some(assistant) = anchor.assistant_message_id.as_deref() {
            ids.push(assistant);
        }
        ids
    }

    /// Returns `true` when `message_id` belongs to the focused turn's prompt or
    /// final assistant reply.
    pub fn is_message_focused(&self, message_id: &str) -> bool {
        self.focused_anchor().is_some_and(|anchor| {
            anchor.user_message_id == message_id
                || anchor.assistant_message_id.as_deref() == Some(message_id)
        })
    }

    /// Advance the focus cursor (`Alt+↑/↓`), wrapping at both transcript edges.
    pub fn step(&mut self, direction: FocusDirection) -> Option<&TurnAnchor> {
        if self.anchors.is_empty() {
            return None;
        }
        let len = self.anchors.len();
        let current = self
            .focused_turn
            .as_deref()
            .and_then(|fork| self.anchors.iter().position(|a| a.fork_uuid == fork));
        let next_index = match (current, direction) {
            (None, FocusDirection::Down) => 0,
            (None, FocusDirection::Up) => len - 1,
            (Some(idx), FocusDirection::Down) => (idx + 1) % len,
            (Some(idx), FocusDirection::Up) => (idx + len - 1) % len,
        };
        self.focused_turn = Some(self.anchors[next_index].fork_uuid.clone());
        self.last_guidance = None;
        self.anchors.get(next_index)
    }

    /// Target message id for Stage's `Ctrl+Alt+S` toggle: prefers the focused
    /// turn's final assistant reply when eligible, falling back to `fallback`.
    pub fn stage_toggle_target<'a>(
        &'a self,
        eligible_stage_ids: &'a [String],
        fallback: Option<&'a str>,
    ) -> Option<&'a str> {
        if let Some(assistant_id) = self
            .focused_anchor()
            .and_then(|anchor| anchor.assistant_message_id.as_deref())
            && eligible_stage_ids.iter().any(|id| id == assistant_id)
        {
            return Some(assistant_id);
        }
        fallback.filter(|target| eligible_stage_ids.iter().any(|id| id == target))
    }

    /// Target fork uuid for `Ctrl+R` regeneration (`None` means regenerate the
    /// latest completed turn).
    pub fn regenerate_target(&self) -> Option<&str> {
        self.focused_turn.as_deref()
    }

    /// Handle `Alt+←/→`: cycle candidates when the inline switcher is armed;
    /// otherwise return explicit shortcut-first guidance (`Ctrl+B` or `Ctrl+R`).
    pub fn handle_candidate_switch(
        &mut self,
        direction: CandidateDirection,
        inline_switcher_armed: bool,
    ) -> CandidateSwitchOutcome {
        if inline_switcher_armed {
            self.last_guidance = None;
            return CandidateSwitchOutcome::CycleInline(direction);
        }
        let message = match self.focused_anchor() {
            Some(anchor) if anchor.has_candidates => {
                "Ctrl+B: open the candidate tree (no switchable candidates on this turn)"
            }
            Some(_) => "Ctrl+R: regenerate this turn (no switchable candidates)",
            None => "Ctrl+R: regenerate the last turn (no switchable candidates)",
        };
        let duplicate_of_previous = self.last_guidance == Some(message);
        self.last_guidance = Some(message);
        CandidateSwitchOutcome::RejectedGuidance {
            message,
            duplicate_of_previous,
        }
    }

    /// Reset guidance dedupe state when an unrelated notice enters the transcript.
    pub fn reset_guidance_dedupe(&mut self) {
        self.last_guidance = None;
    }
}
