use std::path::Path;

use serde_json::{Value, json};
use vesicle_compact::SkillContextLoss;

use crate::{
    runtime::{
        activation::derive_session_activations,
        context::{SessionCatalogRegistry, resolve_engine_eligible_catalog},
        snapshot::SkillCatalogSnapshot,
        sources::ResolveFilesystemSkillsOptions,
        tools::{ActivationBlockStatus, format_skill_activation_block},
    },
    types::SKILL_REATTACH_KIND,
};

/// Total byte budget for all reattach payloads inside one compact checkpoint.
pub const SKILL_REATTACH_BUDGET_BYTES: usize = 16 * 1024;

const REATTACH_PREFIX: &str = "The following Skill procedure remains active after compaction.";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SkillCompactionReattach {
    /// User messages (`kind: "skill-activation-reattach"`) inserted between
    /// the compact summary and retained messages.
    pub reattach: Vec<Value>,
    /// Active Skills whose exact body could not be retained (require reactivation).
    pub lost: Vec<SkillContextLoss>,
}

/// Build `skill-activation-reattach` payloads for `vesicle_compact` within the
/// 16 KiB budget (newest activations kept first, oldest evicted to `lost`).
/// Bodies come strictly from the session's frozen catalog and are hash-checked
/// against the recorded activation so drifted content is never substituted.
#[allow(clippy::too_many_arguments)]
pub fn prepare_skill_compaction_reattach(
    project_root: &Path,
    user_config_dir: &Path,
    session_id: &str,
    engine_id: &str,
    records: &[Value],
    persisted_snapshot: Option<&SkillCatalogSnapshot>,
    context_window: Option<f64>,
    catalog_registry: &SessionCatalogRegistry,
    filesystem_options: &ResolveFilesystemSkillsOptions<'_>,
) -> SkillCompactionReattach {
    let active = derive_session_activations(records);
    if active.is_empty() {
        return SkillCompactionReattach::default();
    }

    let frozen = catalog_registry.resolve_session_catalog(
        project_root,
        user_config_dir,
        engine_id,
        session_id,
        persisted_snapshot,
        context_window,
        filesystem_options,
    );
    let eligible = resolve_engine_eligible_catalog(&frozen, engine_id);

    let mut lost = Vec::new();
    let mut candidates = Vec::new();
    for entry in active {
        let Some(skill) = eligible.by_name.get(&entry.name) else {
            lost.push(SkillContextLoss {
                name: entry.name,
                content_hash: entry.content_hash,
            });
            continue;
        };
        let Some(parsed) = skill.parsed.ok() else {
            lost.push(SkillContextLoss {
                name: entry.name,
                content_hash: entry.content_hash,
            });
            continue;
        };
        if parsed.body_sha256 != entry.content_hash {
            lost.push(SkillContextLoss {
                name: entry.name,
                content_hash: entry.content_hash,
            });
            continue;
        }
        let content = format!(
            "{REATTACH_PREFIX}\n{}",
            format_skill_activation_block(skill, ActivationBlockStatus::Reattached)
        );
        candidates.push((
            SkillContextLoss {
                name: entry.name,
                content_hash: entry.content_hash,
            },
            content,
        ));
    }

    // Evict oldest activations first, keeping newest within 16 KiB budget.
    let mut bytes = 0usize;
    let mut kept = Vec::new();
    let mut budget_lost = Vec::new();
    for (loss_entry, content) in candidates.into_iter().rev() {
        let cost = content.len();
        if bytes + cost > SKILL_REATTACH_BUDGET_BYTES {
            budget_lost.push(loss_entry);
            continue;
        }
        bytes += cost;
        kept.push(json!({
            "role": "user",
            "kind": SKILL_REATTACH_KIND,
            "content": content,
        }));
    }
    kept.reverse();
    budget_lost.reverse();
    budget_lost.extend(lost);

    SkillCompactionReattach {
        reattach: kept,
        lost: budget_lost,
    }
}
