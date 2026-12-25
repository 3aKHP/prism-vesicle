use std::{collections::BTreeMap, path::PathBuf};

use crate::{
    loader::{LoadSkillOptions, load_skill},
    paths::locale_compare,
    types::{DISCOVERY_SCOPES, LoadedSkill, SkillDiagnostic, SkillDiagnosticKind, SkillScope},
};

/// Filesystem discovery precedence, highest first: project > user > harness > host.
pub const DISCOVERY_PRECEDENCE: [SkillScope; 4] = [
    SkillScope::Project,
    SkillScope::User,
    SkillScope::Harness,
    SkillScope::Host,
];

#[derive(Clone, Debug, Default)]
pub struct DiscoverSkillsOptions {
    pub harness_roots: Vec<PathBuf>,
    pub user_roots: Vec<PathBuf>,
    pub project_roots: Vec<PathBuf>,
    pub host_roots: Vec<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct DiscoveryResult {
    pub skills: Vec<LoadedSkill>,
    pub invalid: Vec<LoadedSkill>,
    pub diagnostics: Vec<SkillDiagnostic>,
}

/// Discover and merge skills across the four filesystem scopes. Fail-soft per root.
pub fn discover_skills(options: &DiscoverSkillsOptions) -> DiscoveryResult {
    let mut loaded = Vec::new();
    for scope in DISCOVERY_SCOPES {
        let roots = match scope {
            SkillScope::Harness => &options.harness_roots,
            SkillScope::User => &options.user_roots,
            SkillScope::Project => &options.project_roots,
            SkillScope::Host => &options.host_roots,
            SkillScope::Installed => continue,
        };
        for root in roots {
            loaded.push(load_skill(root, scope, LoadSkillOptions::default()));
        }
    }
    merge_by_precedence(loaded)
}

fn merge_by_precedence(loaded: Vec<LoadedSkill>) -> DiscoveryResult {
    let mut by_name: BTreeMap<String, Vec<LoadedSkill>> = BTreeMap::new();
    for skill in loaded {
        by_name.entry(skill.name.clone()).or_default().push(skill);
    }

    let mut groups: Vec<(String, Vec<LoadedSkill>)> = by_name.into_iter().collect();
    groups.sort_by(|(left, _), (right, _)| locale_compare(left, right));

    let mut skills = Vec::new();
    let mut invalid = Vec::new();
    let mut diagnostics = Vec::new();

    for (name, mut group) in groups {
        let winner_index = pick_winner_index(&group);
        let winner_scope = group[winner_index].scope;
        for (index, entry) in group.iter().enumerate() {
            if index == winner_index {
                continue;
            }
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::Shadowed,
                format!(
                    "Skill \"{name}\" in scope \"{}\" is shadowed by scope \"{winner_scope}\"; the lower-precedence entry is not available.",
                    entry.scope
                ),
            ));
        }
        let winner = group.swap_remove(winner_index);
        if winner.parsed.is_ok() {
            skills.push(winner);
        } else {
            invalid.push(winner);
        }
    }

    DiscoveryResult {
        skills,
        invalid,
        diagnostics,
    }
}

fn pick_winner_index(group: &[LoadedSkill]) -> usize {
    let mut best = 0;
    let mut best_rank = precedence_rank(group[0].scope);
    for (index, candidate) in group.iter().enumerate().skip(1) {
        let rank = precedence_rank(candidate.scope);
        if rank < best_rank {
            best = index;
            best_rank = rank;
        }
    }
    best
}

fn precedence_rank(scope: SkillScope) -> usize {
    DISCOVERY_PRECEDENCE
        .iter()
        .position(|candidate| *candidate == scope)
        .unwrap_or(usize::MAX)
}
