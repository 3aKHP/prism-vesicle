use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use tempfile::TempDir;
use vesicle_process::runtime::build_process_environment;

use crate::{
    paths::{is_symlink_or_reparse, join_relative},
    repo::detect_skill_repo,
    source::{InstallSourceOptions, resolve_skill_root, select_skill_roots},
    store::{InstallSnapshotOptions, SkillProvenance, SkillSourceKind, install_snapshot},
};

/// Install from a local path (directory or local Git repo).
pub fn install_from_local_path(
    source: &Path,
    user_config_dir: &Path,
    options: &InstallSourceOptions,
) -> Result<Vec<SkillProvenance>, String> {
    let absolute = std::path::absolute(source).map_err(|error| error.to_string())?;
    let root_info = fs::symlink_metadata(&absolute)
        .map_err(|_| format!("Source is not a directory: {}", source.display()))?;
    if !root_info.is_dir() || is_symlink_or_reparse(&root_info) {
        return Err(format!("Source is not a directory: {}", source.display()));
    }
    if fs::symlink_metadata(absolute.join(".git")).is_ok() {
        install_from_local_git(&absolute, user_config_dir, options)
    } else {
        install_from_local_directory(&absolute, user_config_dir, options)
    }
}

fn install_from_local_directory(
    absolute: &Path,
    user_config_dir: &Path,
    options: &InstallSourceOptions,
) -> Result<Vec<SkillProvenance>, String> {
    let shape = detect_skill_repo(absolute, None)?;
    let selections = select_skill_roots(&shape, options)?;
    let mut results = Vec::with_capacity(selections.len());
    for skill_root in selections {
        let source_directory = resolve_skill_root(absolute, &skill_root);
        let install_opts = InstallSnapshotOptions {
            source_directory: &source_directory,
            version: None,
            source_kind: SkillSourceKind::LocalDirectory,
            source_identity: Some(absolute.to_string_lossy().into_owned()),
            requested_ref: None,
            resolved_commit: None,
            dirty_source: false,
            skill_root: Some(skill_root),
            enabled: true,
        };
        let provenance =
            install_snapshot(user_config_dir, &install_opts).map_err(|error| error.message)?;
        results.push(provenance);
    }
    Ok(results)
}

fn install_from_local_git(
    repo: &Path,
    user_config_dir: &Path,
    options: &InstallSourceOptions,
) -> Result<Vec<SkillProvenance>, String> {
    if !git_available() {
        return Err(
            "Source is a Git repository but `git` is not on PATH; install Git or pass a non-Git directory."
                .into(),
        );
    }
    let head_sha = run_git(repo, &["rev-parse", "HEAD"])?.trim().to_owned();
    if head_sha.is_empty() {
        return Err("Could not resolve the HEAD commit of the Git repository.".into());
    }
    let status = run_git(repo, &["status", "--porcelain"])?.trim().to_owned();
    let clean = status.is_empty();
    if !clean && !options.include_worktree {
        let preview = status.lines().take(20).collect::<Vec<_>>().join("\n");
        return Err(format!(
            "Git working tree has uncommitted changes; commit them or pass --include-worktree to snapshot the current files:\n{preview}"
        ));
    }

    let scratch = TempDir::with_prefix("vesicle-skill-git-").map_err(|error| error.to_string())?;
    let repo_name = repo
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("repo");
    let staging = scratch.path().join(repo_name);
    fs::create_dir_all(&staging).map_err(|error| error.to_string())?;

    stage_tracked_working_tree(repo, &staging)?;
    let shape = detect_skill_repo(&staging, None)?;
    let selections = select_skill_roots(&shape, options)?;
    let mut results = Vec::with_capacity(selections.len());
    for skill_root in selections {
        let source_directory = resolve_skill_root(&staging, &skill_root);
        let install_opts = InstallSnapshotOptions {
            source_directory: &source_directory,
            version: None,
            source_kind: SkillSourceKind::LocalGit,
            source_identity: Some(repo.to_string_lossy().into_owned()),
            requested_ref: None,
            resolved_commit: Some(head_sha.clone()),
            dirty_source: !clean,
            skill_root: Some(skill_root),
            enabled: true,
        };
        let provenance =
            install_snapshot(user_config_dir, &install_opts).map_err(|error| error.message)?;
        results.push(provenance);
    }
    Ok(results)
}

fn stage_tracked_working_tree(repo: &Path, staging: &Path) -> Result<(), String> {
    let raw = run_git_bytes(repo, &["ls-files", "-z"])?;
    for segment in raw.split(|byte| *byte == 0) {
        if segment.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(segment) else {
            continue;
        };
        let src = join_relative(repo, rel);
        let Ok(info) = fs::symlink_metadata(&src) else {
            continue;
        };
        if !info.is_file() || is_symlink_or_reparse(&info) {
            continue;
        }
        let dst = join_relative(staging, rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::copy(&src, &dst).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn git_available() -> bool {
    let filtered_env = build_process_environment(env::vars_os());
    Command::new("git")
        .arg("--version")
        .env_clear()
        .envs(filtered_env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = run_git_bytes(repo, args)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn run_git_bytes(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let filtered_env = build_process_environment(env::vars_os());
    let repo_arg: PathBuf = repo.to_path_buf();
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_arg)
        .args(args)
        .env_clear()
        .envs(filtered_env)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("git {} failed: {error}", args.join(" ")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!(
                "exit code {}",
                output
                    .status
                    .code()
                    .map_or_else(|| "unknown".into(), |code| code.to_string())
            )
        } else {
            stderr
        };
        return Err(format!("git {} failed: {detail}", args.join(" ")));
    }
    Ok(output.stdout)
}
