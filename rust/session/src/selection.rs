use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::{
    CandidateFileState, SessionError, SessionStore, SnapshotHead, active_session_branch,
    fields::{kind, trim},
    parse_candidate_file_state, records,
};

pub fn build_candidate_tree(records: &[Value]) -> Result<Vec<Value>, SessionError> {
    let Some(first) = records.first() else {
        return Ok(Vec::new());
    };
    let branch = records::branch(records, None)?;
    let active = branch.iter().map(uuid).collect();
    let tree = CandidateTree::new(records, active);
    tree.validate_acyclic(records)?;
    Ok(tree.fork_below(first).into_iter().collect())
}

struct CandidateTree<'a> {
    children: HashMap<&'a str, Vec<&'a Value>>,
    active: HashSet<&'a str>,
}

impl<'a> CandidateTree<'a> {
    fn new(records: &'a [Value], active: HashSet<&'a str>) -> Self {
        let mut children: HashMap<&str, Vec<&Value>> = HashMap::new();
        for record in records {
            if let Some(parent) = record["parentUuid"].as_str() {
                children.entry(parent).or_default().push(record);
            }
        }
        for siblings in children.values_mut() {
            siblings.sort_by_key(|record| timestamp(record));
        }
        Self { children, active }
    }

    fn subtree_endpoint(&self, root: &'a Value, turn: Turn<'a>) -> Option<&'a Value> {
        // Newest-first postorder, with the owning turn carried down each
        // branch. An unanswered continuation cannot become a switch endpoint.
        let mut stack = vec![(root, turn, false)];
        while let Some((record, turn, visited)) = stack.pop() {
            if visited {
                if self.switch_owner(record, turn).is_some() {
                    return Some(record);
                }
                continue;
            }
            let turn = turn.advance(record);
            stack.push((record, turn, true));
            stack.extend(
                self.children(record)
                    .iter()
                    .map(|child| (*child, turn, false)),
            );
        }
        None
    }

    fn switch_owner(&self, record: &Value, turn: Turn<'a>) -> Option<&'a str> {
        if turn.replied && is_content(record) && self.reply_leaf(record) == record {
            return turn.owner;
        }
        None
    }

    fn reply_leaf(&self, root: &'a Value) -> &'a Value {
        let mut endpoint = root;
        while let [next] = self.roots(endpoint).as_slice() {
            if is_authored_prompt(next) {
                break;
            }
            endpoint = next;
        }
        endpoint
    }

    fn children(&self, record: &Value) -> &[&'a Value] {
        self.children.get(uuid(record)).map_or(&[], Vec::as_slice)
    }

    // Check the child index once before projecting overlapping subtrees. Every
    // acyclic chain reaches a root, even if it ends at a missing parent.
    fn validate_acyclic(&self, records: &'a [Value]) -> Result<(), SessionError> {
        let mut unvisited: HashSet<_> = records.iter().map(uuid).collect();
        let mut stack: Vec<_> = records
            .iter()
            .filter(|record| {
                record["parentUuid"]
                    .as_str()
                    .is_none_or(|parent| !unvisited.contains(parent))
            })
            .collect();
        let cycle = || {
            SessionError::new(
                "session.parent_cycle",
                "Candidate tree contains a parent cycle.",
            )
        };
        while let Some(record) = stack.pop() {
            if !unvisited.remove(uuid(record)) {
                return Err(cycle());
            }
            stack.extend(self.children(record));
        }
        if !unvisited.is_empty() {
            return Err(cycle());
        }
        Ok(())
    }

    fn roots(&self, parent: &Value) -> Vec<&'a Value> {
        let mut roots = Vec::new();
        let mut stack: Vec<_> = self.children(parent).iter().rev().copied().collect();
        while let Some(record) = stack.pop() {
            if is_content(record) {
                roots.push(record);
                continue;
            }
            let children = self.children(record);
            if children.iter().any(|entry| is_content(entry)) {
                roots.extend(children.iter().copied().filter(|entry| is_content(entry)));
            } else {
                stack.extend(children.iter().rev().copied());
            }
        }
        roots.sort_by_key(|record| timestamp(record));
        roots
    }

    fn continuations(&self, record: &Value, stack: &mut Vec<&'a Value>) {
        let children = self.children(record);
        if children.iter().any(|child| is_content(child)) {
            stack.extend(
                children
                    .iter()
                    .rev()
                    .copied()
                    .filter(|entry| is_content(entry) && kind(entry) != "candidate-selection"),
            );
        } else {
            stack.extend(
                children
                    .iter()
                    .copied()
                    .filter(|entry| kind(entry) != "candidate-selection"),
            );
        }
    }

    fn first_reply_and_turns(&self, root: &'a Value) -> (Option<&'a Value>, usize) {
        let mut stack = vec![root];
        let mut first_reply = None;
        let mut count = 0;
        while let Some(record) = stack.pop() {
            if record["role"] == "assistant" && first_reply.is_none() {
                first_reply = Some(record);
            }
            count += usize::from(is_authored_prompt(record));
            self.continuations(record, &mut stack);
        }
        (first_reply, count)
    }

    fn fork_below(&self, start: &'a Value) -> Option<Value> {
        let mut current = start;
        loop {
            let roots = self.roots(current);
            match roots.as_slice() {
                [] => return None,
                [next] => current = next,
                _ => {
                    let candidates: Vec<_> = roots
                        .into_iter()
                        .map(|root| self.branch_node(root))
                        .collect();
                    return Some(json!({
                        "forkRecordUuid": current["uuid"], "forkExcerpt": current["content"],
                        "ts": current["ts"], "activePath": self.active.contains(uuid(current)), "candidates": candidates
                    }));
                }
            }
        }
    }

    fn branch_node(&self, root: &'a Value) -> Value {
        let endpoint = self.reply_leaf(root);
        let (reply, turns) = self.first_reply_and_turns(root);
        let excerpt = if root["role"] == "user" {
            root
        } else {
            reply.unwrap_or(root)
        };
        let mut branch = json!({
            "rootUuid": root["uuid"], "endpointUuid": endpoint["uuid"], "excerpt": excerpt["content"],
            "ts": root["ts"], "activePath": self.active.contains(uuid(root)), "authoredTurnCount": turns
        });
        if let Some(reply) = reply {
            branch["replyUuid"] = reply["uuid"].clone();
        }
        if let Some(fork) = self.fork_below(root) {
            branch["fork"] = fork;
        }
        branch
    }
}

fn is_content(record: &Value) -> bool {
    record["role"] != "system"
}
fn uuid(record: &Value) -> &str {
    record["uuid"].as_str().unwrap_or_default()
}
fn timestamp(record: &Value) -> &str {
    record["ts"].as_str().unwrap_or_default()
}

/// Latest usable bundle per leaf, in physical order of the selected bundles.
pub fn candidate_post_states(
    records: &[Value],
    valid_path: impl Fn(&str) -> bool,
) -> Vec<CandidateFileState> {
    let mut leaves = HashSet::new();
    let mut bundles: Vec<_> = records
        .iter()
        .rev()
        .filter_map(|record| {
            let metadata = &record["metadata"];
            let leaf = metadata["leafUuid"].as_str()?;
            if leaves.contains(leaf) {
                return None;
            }
            let parsed = parse_candidate_file_state(metadata, &valid_path)?;
            leaves.insert(leaf);
            Some(parsed)
        })
        .collect();
    bundles.reverse();
    bundles
}

#[derive(Clone, Copy, Default)]
struct Turn<'a> {
    owner: Option<&'a str>,
    replied: bool,
}

impl<'a> Turn<'a> {
    fn advance(self, record: &'a Value) -> Self {
        if is_authored_prompt(record) {
            return Self {
                owner: Some(uuid(record)),
                replied: false,
            };
        }
        Self {
            replied: self.replied || record["role"] == "assistant",
            ..self
        }
    }

    fn from_branch(branch: Vec<&'a Value>) -> Self {
        branch.into_iter().fold(Self::default(), Self::advance)
    }
}

fn is_authored_prompt(record: &Value) -> bool {
    record["role"] == "user"
        && ![
            "gate-resolution",
            "user-question-answer",
            "compact-summary",
            "background-process-results",
            "subagent-results",
            "quality-rewrite-feedback",
            "engine-handoff",
            "queued-user-message",
        ]
        .contains(&kind(record))
        && record["content"]
            .as_str()
            .is_some_and(|text| !trim(text).is_empty())
}

/// Exposed candidate endpoints in the order their subtrees were created.
pub fn enumerate_candidate_leaves<'a>(
    records: &'a [Value],
    fork: &str,
) -> Result<Vec<&'a Value>, SessionError> {
    let tree = CandidateTree::new(records, HashSet::new());
    tree.validate_acyclic(records)?;
    let Some(record) = records.iter().find(|record| uuid(record) == fork) else {
        return Ok(Vec::new());
    };
    let turn = Turn::from_branch(active_session_branch(records, SnapshotHead::At(fork))?);
    Ok(tree
        .roots(record)
        .into_iter()
        .filter_map(|root| tree.subtree_endpoint(root, turn))
        .collect())
}

/// The closest authored user turn in the candidate's ancestry.
pub fn owner_fork_of_leaf<'a>(
    records: &'a [Value],
    leaf: &str,
) -> Result<Option<&'a str>, SessionError> {
    Ok(active_session_branch(records, SnapshotHead::At(leaf))?
        .into_iter()
        .rev()
        .find(|record| is_authored_prompt(record))
        .map(uuid))
}

/// Accept both a display reply endpoint and the deepest continuation endpoint.
pub fn validate_candidate_leaf<'a>(
    records: &'a [Value],
    leaf: &str,
) -> Result<&'a str, SessionError> {
    let invalid = || {
        SessionError::new(
            "session.invalid_candidate",
            format!("No completed candidate owns leaf {leaf}."),
        )
    };
    let branch = active_session_branch(records, SnapshotHead::At(leaf))?;
    let record = *branch.last().ok_or_else(invalid)?;
    let turn = Turn::from_branch(branch);
    let tree = CandidateTree::new(records, HashSet::new());
    tree.validate_acyclic(records)?;
    tree.switch_owner(record, turn).ok_or_else(invalid)
}

pub fn append_candidate_selection<'a>(
    store: &SessionStore,
    records: &[Value],
    expected_head: &str,
    fork: &str,
    leaf: &'a str,
    mut file_events: Vec<(&'a str, Value)>,
) -> Result<Value, SessionError> {
    if validate_candidate_leaf(records, leaf)? != fork {
        return Err(SessionError::new(
            "session.invalid_candidate",
            "The selected leaf belongs to another fork.",
        ));
    }
    file_events.push((
        leaf,
        json!({
            "role": "system", "content": "",
            "metadata": {
                "kind": "candidate-selection", "forkPointUuid": fork, "selectedLeafUuid": leaf
            }
        }),
    ));
    let mut appended = store.append_at_parents_if_head(expected_head, file_events)?;
    Ok(appended.pop().expect("appended selection"))
}
