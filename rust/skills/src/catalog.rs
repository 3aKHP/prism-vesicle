use std::collections::HashSet;

use crate::{
    parser::sha256_hex,
    paths::locale_compare,
    types::{
        LoadedSkill, OmittedSkill, SkillCatalog, SkillCatalogEntry, SkillDiagnostic,
        SkillDiagnosticKind, SkillScope,
    },
};

/// Full catalog omission precedence, highest first.
const CATALOG_PRECEDENCE: [SkillScope; 5] = [
    SkillScope::Project,
    SkillScope::User,
    SkillScope::Installed,
    SkillScope::Harness,
    SkillScope::Host,
];

const FALLBACK_BUDGET_BYTES: usize = 8 * 1024;
const SHORTENED_DESCRIPTION_CHARS: usize = 160;
const MIN_DESCRIPTION_CHARS: usize = 80;
const BYTES_PER_TOKEN: usize = 2;

#[derive(Clone, Copy, Debug, Default)]
pub struct BuildCatalogOptions {
    /// Model context window in tokens, if known.
    pub context_window: Option<f64>,
    /// Explicit byte budget override (used by tests).
    pub budget_bytes: Option<usize>,
}

#[derive(Clone)]
struct Candidate {
    entry: SkillCatalogEntry,
    scope: SkillScope,
    body_sha256: String,
    precedence_rank: usize,
    original_description: String,
}

/// Build the bounded, frozen routing catalog from valid discovery winners.
pub fn build_catalog(
    skills: &[LoadedSkill],
    options: BuildCatalogOptions,
) -> Result<SkillCatalog, String> {
    let budget = options
        .budget_bytes
        .unwrap_or_else(|| derive_budget_bytes(options.context_window));
    let mut candidates = Vec::with_capacity(skills.len());
    for skill in skills {
        candidates.push(to_candidate(skill)?);
    }
    candidates.sort_by(|left, right| locale_compare(&left.entry.name, &right.entry.name));

    let kept = apply_budget(&candidates, budget);
    let kept_ids: HashSet<(String, SkillScope)> = kept
        .iter()
        .map(|candidate| (candidate.entry.name.clone(), candidate.scope))
        .collect();
    let omitted: Vec<OmittedSkill> = candidates
        .iter()
        .filter(|candidate| !kept_ids.contains(&(candidate.entry.name.clone(), candidate.scope)))
        .map(|candidate| OmittedSkill {
            name: candidate.entry.name.clone(),
            scope: candidate.scope,
            reason: "omitted to respect the catalog budget".into(),
        })
        .collect();

    let mut diagnostics = Vec::new();
    if !omitted.is_empty() {
        diagnostics.push(SkillDiagnostic::new(
            SkillDiagnosticKind::Invalid,
            format!(
                "{} skill(s) omitted to respect the {budget}-byte catalog budget.",
                omitted.len()
            ),
        ));
    }

    let hash = compute_entries_hash(
        &kept
            .iter()
            .map(|candidate| {
                (
                    candidate.entry.name.as_str(),
                    candidate.scope.as_str(),
                    candidate.body_sha256.as_str(),
                )
            })
            .collect::<Vec<_>>(),
    );

    let mut entries: Vec<SkillCatalogEntry> =
        kept.into_iter().map(|candidate| candidate.entry).collect();
    entries.sort_by(|left, right| locale_compare(&left.name, &right.name));

    Ok(SkillCatalog {
        entries,
        hash,
        omitted,
        diagnostics,
    })
}

/// Deterministic SHA-256 over sorted `name\0scope\0bodySha256` lines.
pub fn compute_entries_hash(entries: &[(&str, &str, &str)]) -> String {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| locale_compare(left.0, right.0));
    let payload = sorted
        .into_iter()
        .map(|(name, scope, hash)| format!("{name}\0{scope}\0{hash}"))
        .collect::<Vec<_>>()
        .join("\n");
    sha256_hex(payload.as_bytes())
}

fn to_candidate(skill: &LoadedSkill) -> Result<Candidate, String> {
    let Some(parsed) = skill.parsed.ok() else {
        return Err(format!("Cannot catalog invalid skill \"{}\".", skill.name));
    };
    Ok(Candidate {
        entry: SkillCatalogEntry {
            name: skill.name.clone(),
            description: parsed.metadata.description.clone(),
            scope: skill.scope,
        },
        scope: skill.scope,
        body_sha256: parsed.body_sha256.clone(),
        precedence_rank: precedence_rank(skill.scope),
        original_description: parsed.metadata.description.clone(),
    })
}

fn apply_budget(candidates: &[Candidate], budget: usize) -> Vec<Candidate> {
    if catalog_bytes(candidates) <= budget {
        return candidates.to_vec();
    }
    let shortened: Vec<Candidate> = candidates
        .iter()
        .map(|candidate| with_description(candidate, SHORTENED_DESCRIPTION_CHARS))
        .collect();
    if catalog_bytes(&shortened) <= budget {
        return shortened;
    }
    let minimal: Vec<Candidate> = candidates
        .iter()
        .map(|candidate| with_description(candidate, MIN_DESCRIPTION_CHARS))
        .collect();
    if catalog_bytes(&minimal) <= budget {
        return minimal;
    }

    let mut indices: Vec<usize> = (0..minimal.len()).collect();
    indices.sort_by(|&left, &right| {
        minimal[right]
            .precedence_rank
            .cmp(&minimal[left].precedence_rank)
            .then_with(|| locale_compare(&minimal[right].entry.name, &minimal[left].entry.name))
    });

    let mut active = vec![true; minimal.len()];
    let mut active_count = minimal.len();
    for idx in indices {
        if current_bytes(&minimal, &active) <= budget || active_count <= 1 {
            break;
        }
        active[idx] = false;
        active_count -= 1;
    }

    minimal
        .into_iter()
        .enumerate()
        .filter_map(|(idx, candidate)| active[idx].then_some(candidate))
        .collect()
}

fn current_bytes(candidates: &[Candidate], active: &[bool]) -> usize {
    candidates
        .iter()
        .enumerate()
        .filter(|(idx, _)| active[*idx])
        .map(|(_, candidate)| entry_bytes(&candidate.entry))
        .sum()
}

fn catalog_bytes(candidates: &[Candidate]) -> usize {
    candidates
        .iter()
        .map(|candidate| entry_bytes(&candidate.entry))
        .sum()
}

fn entry_bytes(entry: &SkillCatalogEntry) -> usize {
    entry.name.len() + entry.description.len() + entry.scope.as_str().len() + 3
}

fn with_description(candidate: &Candidate, max_chars: usize) -> Candidate {
    let mut updated = candidate.clone();
    updated.entry.description = truncate(&candidate.original_description, max_chars);
    updated
}

pub(crate) fn truncate(value: &str, max_chars: usize) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= max_chars {
        return value.to_owned();
    }
    let prefix: String = chars
        .into_iter()
        .take(max_chars.saturating_sub(1).max(1))
        .collect();
    format!("{prefix}…")
}

fn derive_budget_bytes(context_window: Option<f64>) -> usize {
    match context_window {
        Some(window) if window.is_finite() && window > 0.0 => {
            ((window * 0.02).floor().max(1.0) as usize) * BYTES_PER_TOKEN
        }
        _ => FALLBACK_BUDGET_BYTES,
    }
}

fn precedence_rank(scope: SkillScope) -> usize {
    CATALOG_PRECEDENCE
        .iter()
        .position(|candidate| *candidate == scope)
        .unwrap_or(usize::MAX)
}
