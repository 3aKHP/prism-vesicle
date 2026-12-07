use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::Report;

pub(super) fn record_drift(
    report: &mut Report<'_>,
    persisted: Option<&Value>,
    fresh: Value,
    records: &[Value],
) {
    let entries = fresh["entries"].as_array().expect("catalog entries");
    let fresh_by_name: BTreeMap<_, _> = entries
        .iter()
        .filter_map(|entry| Some((entry["name"].as_str()?, entry["bodySha256"].as_str()?)))
        .collect();
    let reactivate: BTreeSet<_> = activations(records)
        .into_iter()
        .filter_map(|(name, hash)| {
            fresh_by_name
                .get(name)
                .is_some_and(|fresh| *fresh != hash)
                .then_some(name)
        })
        .collect();
    if let Some(persisted) = persisted {
        let old_entries = persisted["entries"]
            .as_array()
            .expect("persisted catalog entries");
        let mut old_names = BTreeSet::new();
        for entry in old_entries {
            let Some(name) = entry["name"].as_str() else {
                continue;
            };
            old_names.insert(name);
            match fresh_by_name.get(name) {
                None => report.warn("resume", format!("Skill \"{name}\" no longer resolves under the current installation and will leave the catalog.")),
                Some(hash) if entry["bodySha256"] != *hash => {
                    let consequence = if reactivate.contains(name) { format!(" {name} must be activated again.") } else { String::new() };
                    report.warn("resume", format!("Skill \"{name}\" changed since this session froze it; the migration re-freezes the catalog at its current content.{consequence}"));
                }
                _ => {}
            }
        }
        let added: Vec<_> = entries
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .filter(|name| !old_names.contains(name))
            .collect();
        if !added.is_empty() {
            report.warn(
                "resume",
                format!(
                    "{} Skill(s) not in the frozen catalog will join it: {}.",
                    added.len(),
                    added.join(", ")
                ),
            );
        }
    }
    if persisted.is_some() || !entries.is_empty() || fresh["diagnosticsCount"] != 0 {
        report.skill_refreeze = Some(json!({"snapshot": fresh, "reactivate": reactivate}));
    }
}

fn activations(records: &[Value]) -> BTreeMap<&str, &str> {
    let mut active = BTreeMap::new();
    for record in records {
        let metadata = &record["metadata"];
        let role = record["role"].as_str();
        match (role, metadata["kind"].as_str()) {
            (Some("system"), Some("compact-checkpoint-v1")) => {
                active.clear();
                for message in metadata["checkpoint"]["replacementMessages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    if message["kind"] == "skill-activation-reattach"
                        && let Some(content) = message["content"].as_str()
                        && let Some((name, hash)) = content.lines().find_map(reattached)
                    {
                        active.insert(name, hash);
                    }
                }
            }
            (Some("system"), Some("skill-context-lost")) => {
                for entry in metadata["skills"].as_array().into_iter().flatten() {
                    if let Some(name) = entry["name"].as_str() {
                        active.remove(name);
                    }
                }
            }
            (Some("user"), Some("skill-activation")) => add_activation(&mut active, metadata),
            (Some("tool"), _) if metadata["skillEvent"]["kind"] == "skill_activation" => {
                add_activation(&mut active, &metadata["skillEvent"]);
            }
            _ => {}
        }
    }
    active
}

fn add_activation<'a>(active: &mut BTreeMap<&'a str, &'a str>, entry: &'a Value) {
    if let (Some(name), Some(hash)) = (entry["name"].as_str(), entry["contentHash"].as_str()) {
        active.insert(name, hash);
    }
}

fn reattached(line: &str) -> Option<(&str, &str)> {
    let (name, tail) = line
        .strip_prefix("[skill_activation name=\"")?
        .split_once("\" scope=\"")?;
    let (scope, tail) = tail.split_once("\" hash=\"")?;
    let hash = tail.strip_suffix("\" status=\"reattached\"]")?;
    (!name.is_empty()
        && !name.contains('"')
        && !scope.contains('"')
        && hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some((name, hash))
}
