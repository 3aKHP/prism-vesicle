use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};

use crate::{
    SessionError,
    fields::{array, array_of, kind, trim},
    identity, records,
};

pub fn build_candidate_tree(records: &[Value]) -> Result<Vec<Value>, SessionError> {
    let Some(first) = records.first() else {
        return Ok(Vec::new());
    };
    let branch = records::branch(records, None)?;
    let active = branch.iter().map(uuid).collect();
    let mut children: HashMap<&str, Vec<&Value>> = HashMap::new();
    for record in records {
        if let Some(parent) = record["parentUuid"].as_str() {
            children.entry(parent).or_default().push(record);
        }
    }
    for siblings in children.values_mut() {
        siblings.sort_by_key(|record| timestamp(record));
    }
    let tree = CandidateTree { children, active };
    tree.validate_acyclic(records)?;
    Ok(tree.fork_below(first).into_iter().collect())
}

struct CandidateTree<'a> {
    children: HashMap<&'a str, Vec<&'a Value>>,
    active: HashSet<&'a str>,
}

impl<'a> CandidateTree<'a> {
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
        let mut endpoint = root;
        while let [next] = self.roots(endpoint).as_slice() {
            if is_authored_prompt(next) {
                break;
            }
            endpoint = next;
        }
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
pub fn candidate_post_states(records: &[Value]) -> Vec<Value> {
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
            let parsed = bundle(metadata)?;
            leaves.insert(leaf);
            Some(parsed)
        })
        .collect();
    bundles.reverse();
    bundles
}

fn bundle(metadata: &Value) -> Option<Value> {
    if metadata["kind"] != "candidate-file-state" || metadata["version"].as_f64() != Some(2.0) {
        return None;
    }
    let fork = metadata["forkPointUuid"].as_str()?;
    let leaf = metadata["leafUuid"].as_str()?;
    // TS accepts an empty array as an empty object via Object.entries.
    let files = if metadata["files"].as_array().is_some_and(Vec::is_empty) {
        json!({})
    } else {
        let files = metadata["files"].as_object()?;
        if !files.iter().all(|(path, entry)| {
            valid_path(path)
                && entry
                    .get("backup")
                    .is_some_and(|backup| backup.is_null() || identity::hash(backup))
        }) {
            return None;
        }
        metadata["files"].clone()
    };
    let mut parsed = json!({
        "kind": "candidate-file-state", "version": 2, "forkPointUuid": fork, "leafUuid": leaf,
        "files": files, "timestamp": metadata["timestamp"].as_str().unwrap_or_default()
    });
    if let Some(untracked) = metadata.get("untracked") {
        if !array_of(untracked, |path| path.as_str().is_some_and(valid_path)) {
            return None;
        }
        if !array(untracked).is_empty() {
            parsed["untracked"] = untracked.clone();
        }
    }
    if metadata["taintedByHostProcess"] == true {
        parsed["taintedByHostProcess"] = json!(true);
    }
    Some(parsed)
}

fn valid_path(path: &str) -> bool {
    !path.contains('\\')
        && path
            .split('/')
            .all(|segment| !["", ".", ".."].contains(&segment))
        && path.split('/').next().is_some_and(|root| {
            [
                "source_materials",
                "workspace",
                "novels",
                "reports",
                "test_runs",
                "tmp",
            ]
            .contains(&root)
        })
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
