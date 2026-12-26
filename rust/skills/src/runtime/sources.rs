use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

use vesicle_harness::{AssetStack, bundled_root, host_assets_dir, load_selection};

use crate::{
    catalog::{BuildCatalogOptions, build_catalog},
    disabled::{project_disabled_path, read_disabled_names, user_disabled_path},
    discovery::{DiscoverSkillsOptions, DiscoveryResult, discover_skills},
    loader::{
        LoadSkillOptions, SKILL_FILE_NAME, list_child_skill_roots, load_skill, skill_root_exists,
    },
    store::{read_active_index, skill_store_directory},
    types::{LoadedSkill, SkillCatalog, SkillDiagnostic, SkillDiagnosticKind, SkillScope},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FilesystemSkillCounts {
    pub host: usize,
    pub harness: usize,
    pub user: usize,
    pub project: usize,
}

#[derive(Clone, Debug)]
pub struct FilesystemSkillInspection {
    pub result: DiscoveryResult,
    pub counts: FilesystemSkillCounts,
}

#[derive(Clone, Default)]
pub struct ResolveFilesystemSkillsOptions<'a> {
    /// Override package-owned `host-assets/` directory.
    pub host_assets_directory: Option<&'a Path>,
    /// Pre-resolved Harness `AssetStack` (if omitted, resolves best-effort from project/user/bundle).
    pub asset_stack: Option<&'a AssetStack<'a>>,
    /// Override Harness skill root directories directly (useful in tests).
    pub harness_roots_override: Option<Vec<PathBuf>>,
}

/// Shared filesystem Skill source resolver used by CLI inspection and session
/// catalog resolution.
pub fn resolve_filesystem_skills(
    project_root: &Path,
    user_config_dir: &Path,
    options: &ResolveFilesystemSkillsOptions<'_>,
) -> FilesystemSkillInspection {
    let host_roots = resolve_host_skill_roots(options);
    let harness_roots = match &options.harness_roots_override {
        Some(roots) => roots.clone(),
        None => resolve_harness_skill_roots(project_root, user_config_dir, options.asset_stack),
    };
    let user_roots = list_child_skill_roots(&user_config_dir.join("skills"), SKILL_FILE_NAME);
    let project_roots = list_child_skill_roots(
        &project_root.join(".agents").join("skills"),
        SKILL_FILE_NAME,
    );

    let counts = FilesystemSkillCounts {
        host: host_roots.len(),
        harness: harness_roots.len(),
        user: user_roots.len(),
        project: project_roots.len(),
    };

    let result = discover_skills(&DiscoverSkillsOptions {
        harness_roots,
        user_roots,
        project_roots,
        host_roots,
    });
    FilesystemSkillInspection { result, counts }
}

fn resolve_host_skill_roots(options: &ResolveFilesystemSkillsOptions<'_>) -> Vec<PathBuf> {
    let host_dir = if let Some(dir) = options.host_assets_directory {
        Some(dir.to_path_buf())
    } else if let Some(env_dir) = env::var_os("VESICLE_HOST_ASSETS_DIR").filter(|v| !v.is_empty()) {
        Some(PathBuf::from(env_dir))
    } else {
        bundled_root().ok().map(|root| host_assets_dir(&root))
    };
    match host_dir {
        Some(dir) => list_child_skill_roots(&dir.join("skills"), SKILL_FILE_NAME),
        None => Vec::new(),
    }
}

fn resolve_harness_skill_roots(
    project_root: &Path,
    user_config_dir: &Path,
    asset_stack: Option<&AssetStack<'_>>,
) -> Vec<PathBuf> {
    if let Some(stack) = asset_stack {
        return harness_roots_from_stack(stack);
    }
    let Ok(bundle) = bundled_root() else {
        return Vec::new();
    };
    let Ok(selection) = load_selection(project_root, user_config_dir, &bundle) else {
        return Vec::new();
    };
    let stack = AssetStack::new(&selection, project_root, user_config_dir, &bundle);
    harness_roots_from_stack(&stack)
}

fn harness_roots_from_stack(stack: &AssetStack<'_>) -> Vec<PathBuf> {
    let Ok(files) = stack.effective_files("assets/skills") else {
        return Vec::new();
    };
    let Ok(layers) = stack.layers() else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for file in files {
        let Some(name) = file
            .strip_prefix("assets/skills/")
            .and_then(|rest| rest.strip_suffix("/SKILL.md"))
            .filter(|name| !name.is_empty() && !name.contains('/'))
        else {
            continue;
        };
        // Find the highest-precedence layer that supplies this SKILL.md.
        for layer in &layers {
            let candidate = layer.directory.join("skills").join(name);
            if skill_root_exists(&candidate, SKILL_FILE_NAME) {
                roots.push(candidate);
                break;
            }
        }
    }
    roots
}

/// Session-facing resolved catalog pairing the safe routing view with the
/// host-internal `by_name` map.
#[derive(Clone, Debug)]
pub struct ResolvedSkillCatalog {
    pub catalog: SkillCatalog,
    pub by_name: BTreeMap<String, LoadedSkill>,
}

/// Resolve the effective session catalog across all 5 scopes (`project`, `user`,
/// `installed`, `harness`, `host` in precedence order), applying disable lists
/// and context budget. Stage stays Skill-less and resolves to an empty catalog.
pub fn resolve_skill_catalog(
    project_root: &Path,
    user_config_dir: &Path,
    engine_id: &str,
    context_window: Option<f64>,
    options: &ResolveFilesystemSkillsOptions<'_>,
) -> ResolvedSkillCatalog {
    if engine_id == "stage" {
        let empty = build_catalog(
            &[],
            BuildCatalogOptions {
                context_window,
                budget_bytes: None,
            },
        )
        .expect("empty catalog");
        return ResolvedSkillCatalog {
            catalog: empty,
            by_name: BTreeMap::new(),
        };
    }

    let mut diagnostics = Vec::new();
    let inspection = resolve_filesystem_skills(project_root, user_config_dir, options);
    diagnostics.extend(inspection.result.diagnostics);

    let mut winners: BTreeMap<String, LoadedSkill> = inspection
        .result
        .skills
        .into_iter()
        .map(|skill| (skill.name.clone(), skill))
        .collect();

    for installed in load_installed_skills(user_config_dir, &mut diagnostics) {
        if let Some(existing) = winners.get(&installed.name) {
            if !matches!(existing.scope, SkillScope::Harness | SkillScope::Host) {
                diagnostics.push(shadowed_diagnostic(&installed, existing));
                continue;
            }
            diagnostics.push(shadowed_diagnostic(existing, &installed));
        }
        winners.insert(installed.name.clone(), installed);
    }

    let user_disabled =
        read_disabled_names(&user_disabled_path(user_config_dir)).unwrap_or_default();
    let project_disabled =
        read_disabled_names(&project_disabled_path(project_root)).unwrap_or_default();

    let names: Vec<String> = winners.keys().cloned().collect();
    for name in names {
        let scope = winners.get(&name).map(|s| s.scope);
        match scope {
            Some(scope @ (SkillScope::User | SkillScope::Host))
                if user_disabled.contains(&name) =>
            {
                winners.remove(&name);
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::Shadowed,
                    format!(
                        "Skill \"{name}\" in scope \"{scope}\" is disabled and excluded from the catalog."
                    ),
                ));
            }
            Some(SkillScope::Project) if project_disabled.contains(&name) => {
                winners.remove(&name);
                diagnostics.push(SkillDiagnostic::new(
                    SkillDiagnosticKind::Shadowed,
                    format!(
                        "Skill \"{name}\" in scope \"project\" is disabled and excluded from the catalog."
                    ),
                ));
            }
            _ => {}
        }
    }

    let winner_list: Vec<LoadedSkill> = winners.values().cloned().collect();
    let mut catalog = build_catalog(
        &winner_list,
        BuildCatalogOptions {
            context_window,
            budget_bytes: None,
        },
    )
    .expect("all winners are valid skills");
    catalog.diagnostics.extend(diagnostics);

    let mut by_name = BTreeMap::new();
    for entry in &catalog.entries {
        if let Some(winner) = winners.remove(&entry.name) {
            by_name.insert(entry.name.clone(), winner);
        }
    }

    ResolvedSkillCatalog { catalog, by_name }
}

/// Names available for `activate_skill`, in catalog order.
pub fn catalog_names(resolved: &ResolvedSkillCatalog) -> Vec<String> {
    resolved
        .catalog
        .entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

fn load_installed_skills(
    user_config_dir: &Path,
    diagnostics: &mut Vec<SkillDiagnostic>,
) -> Vec<LoadedSkill> {
    let index = match read_active_index(user_config_dir) {
        Ok(index) => index,
        Err(error) => {
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ReadError,
                format!(
                    "Skill Store index is unreadable ({}); installed skills are unavailable.",
                    error.message
                ),
            ));
            return Vec::new();
        }
    };
    let store_dir = skill_store_directory(user_config_dir);
    let mut skills = Vec::new();
    for entry in index.entries {
        if !entry.enabled {
            continue;
        }
        let root = store_dir.join(&entry.name).join(&entry.version);
        if !skill_root_exists(&root, SKILL_FILE_NAME) {
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::ReadError,
                format!(
                    "Installed skill \"{}\" ({}) is missing from the Skill Store; it is unavailable.",
                    entry.name, entry.version
                ),
            ));
            continue;
        }
        let loaded = load_skill(
            &root,
            SkillScope::Installed,
            LoadSkillOptions {
                skill_file_name: None,
                expected_name: Some(&entry.name),
            },
        );
        if loaded.parsed.is_ok() {
            skills.push(loaded);
        } else {
            let reason = loaded
                .parsed
                .diagnostics()
                .first()
                .map(|diagnostic| diagnostic.message.as_str())
                .unwrap_or("unknown validation failure");
            diagnostics.push(SkillDiagnostic::new(
                SkillDiagnosticKind::Invalid,
                format!(
                    "Installed skill \"{}\" ({}) is no longer valid: {reason}",
                    entry.name, entry.version
                ),
            ));
        }
    }
    skills
}

fn shadowed_diagnostic(loser: &LoadedSkill, winner: &LoadedSkill) -> SkillDiagnostic {
    SkillDiagnostic::new(
        SkillDiagnosticKind::Shadowed,
        format!(
            "Skill \"{}\" in scope \"{}\" is shadowed by scope \"{}\"; the lower-precedence entry is not available.",
            loser.name, loser.scope, winner.scope
        ),
    )
}
