pub mod github;
pub mod local;

use std::path::{Path, PathBuf};

use crate::{
    paths::join_relative,
    repo::SkillRepoShape,
    store::{SkillProvenance, SkillSourceKind, read_active_index, read_provenance},
};

pub use github::{
    GitHubHttpClient, GitHubHttpResponse, GitHubSource, ReqwestGitHubClient, install_from_github,
    is_remote_source, parse_github_url,
};
pub use local::install_from_local_path;

#[derive(Clone, Debug, Default)]
pub struct InstallSourceOptions {
    pub git_ref: Option<String>,
    pub path: Option<String>,
    pub all: bool,
    pub include_worktree: bool,
    pub github_token: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SkillUpdateResult {
    pub provenance: SkillProvenance,
    pub changed: bool,
    pub previous_version: Option<String>,
}

/// Resolve a detected repo shape into the skill roots to install.
pub fn select_skill_roots(
    shape: &SkillRepoShape,
    options: &InstallSourceOptions,
) -> Result<Vec<String>, String> {
    let explicit = options.path.as_deref();
    match shape {
        SkillRepoShape::None => Err("No SKILL.md found in the source.".into()),
        SkillRepoShape::RootSkill { .. } => {
            if let Some(path) = explicit
                && path != "."
            {
                return Err(format!(
                    "--path \"{path}\" does not match the repository root, which is itself a Skill."
                ));
            }
            Ok(vec![".".into()])
        }
        SkillRepoShape::SingleNested { skill_root } => {
            if let Some(path) = explicit
                && path != skill_root
            {
                return Err(format!(
                    "--path \"{path}\" was not found; the detected Skill root is \"{skill_root}\"."
                ));
            }
            Ok(vec![skill_root.clone()])
        }
        SkillRepoShape::SkillsCollection { skill_roots }
        | SkillRepoShape::MultiArbitrary { skill_roots } => {
            if let Some(path) = explicit {
                if !skill_roots.iter().any(|candidate| candidate == path) {
                    return Err(format!(
                        "--path \"{path}\" was not found among the detected Skills."
                    ));
                }
                return Ok(vec![path.to_owned()]);
            }
            if options.all {
                return Ok(skill_roots.clone());
            }
            let list = skill_roots
                .iter()
                .map(|candidate| format!("  {candidate}"))
                .collect::<Vec<_>>()
                .join("\n");
            Err(format!(
                "Multiple Skills found; specify --path <root> or --all:\n{list}"
            ))
        }
    }
}

/// Resolve a repo-relative POSIX skill root against a staging/source directory.
pub fn resolve_skill_root(base: &Path, skill_root: &str) -> PathBuf {
    if skill_root == "." {
        base.to_path_buf()
    } else {
        join_relative(base, skill_root)
    }
}

/// Install dispatcher: routes remote URLs to GitHub acquisition and local paths
/// to local directory / local Git acquisition.
pub fn install_from_source(
    source: &str,
    user_config_dir: &Path,
    options: &InstallSourceOptions,
    http_client: Option<&dyn GitHubHttpClient>,
) -> Result<Vec<SkillProvenance>, String> {
    if is_remote_source(source) {
        let default_client;
        let client: &dyn GitHubHttpClient = match http_client {
            Some(client) => client,
            None => {
                default_client = ReqwestGitHubClient::new()?;
                &default_client
            }
        };
        install_from_github(source, user_config_dir, options, client)
    } else {
        install_from_local_path(Path::new(source), user_config_dir, options)
    }
}

/// Re-acquire an installed skill from its recorded provenance source.
pub fn update_skill(
    name: &str,
    user_config_dir: &Path,
    github_token: Option<String>,
    http_client: Option<&dyn GitHubHttpClient>,
) -> Result<SkillUpdateResult, String> {
    let index = read_active_index(user_config_dir).map_err(|error| error.message)?;
    let Some(entry) = index.entries.iter().find(|item| item.name == name) else {
        return Err(format!("No installed skill named \"{name}\"."));
    };
    let Some(previous) =
        read_provenance(user_config_dir, name, &entry.version).map_err(|error| error.message)?
    else {
        return Err(format!(
            "Installed version metadata for \"{name}\" is missing."
        ));
    };

    let results = match previous.source_kind {
        SkillSourceKind::Github => {
            let identity = previous.source_identity.as_deref().unwrap_or_default();
            let Some((owner, repo)) = identity.split_once('/') else {
                return Err(format!(
                    "Cannot update \"{name}\": GitHub source identity is incomplete."
                ));
            };
            if owner.is_empty() || repo.is_empty() {
                return Err(format!(
                    "Cannot update \"{name}\": GitHub source identity is incomplete."
                ));
            }
            let url = match &previous.requested_ref {
                Some(git_ref) => format!("https://github.com/{owner}/{repo}/tree/{git_ref}"),
                None => format!("https://github.com/{owner}/{repo}"),
            };
            let opts = InstallSourceOptions {
                git_ref: previous.requested_ref.clone(),
                path: Some(previous.skill_root.clone()),
                all: false,
                include_worktree: false,
                github_token,
            };
            let default_client;
            let client: &dyn GitHubHttpClient = match http_client {
                Some(client) => client,
                None => {
                    default_client = ReqwestGitHubClient::new()?;
                    &default_client
                }
            };
            install_from_github(&url, user_config_dir, &opts, client)?
        }
        SkillSourceKind::LocalDirectory | SkillSourceKind::LocalGit => {
            let Some(source_path) = previous.source_identity.as_deref() else {
                return Err(format!(
                    "Cannot update \"{name}\": no source path is recorded."
                ));
            };
            let opts = InstallSourceOptions {
                git_ref: None,
                path: Some(previous.skill_root.clone()),
                all: false,
                include_worktree: previous.dirty_source == Some(true),
                github_token: None,
            };
            install_from_local_path(Path::new(source_path), user_config_dir, &opts)?
        }
    };

    let provenance = results
        .iter()
        .find(|item| item.name == name)
        .or_else(|| results.first())
        .cloned()
        .ok_or_else(|| format!("Update of \"{name}\" did not produce a skill."))?;
    let changed = provenance.version != entry.version;
    Ok(SkillUpdateResult {
        provenance,
        changed,
        previous_version: changed.then(|| entry.version.clone()),
    })
}
