use std::{
    env, fs,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use serde_json::Value;
use tempfile::TempDir;
use vesicle_process::runtime::{
    DEFAULT_PROCESS_TIMEOUT_MS, ProcessOptions, build_process_environment, execute_process_argv,
};

use crate::{
    loader::SKILL_FILE_NAME,
    parser::{is_valid_skill_name, parse_skill_markdown},
    paths::is_symlink_or_reparse,
    repo::detect_skill_repo,
    source::{InstallSourceOptions, resolve_skill_root, select_skill_roots},
    store::{InstallSnapshotOptions, SkillProvenance, SkillSourceKind, install_snapshot},
    types::ParseSkillResult,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GitHubSource {
    pub owner: String,
    pub repo: String,
    pub git_ref: Option<String>,
    pub subpath: Option<String>,
}

#[derive(Clone, Debug)]
pub struct GitHubHttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Injectable HTTP seam for GitHub API & tarball downloads so offline tests
/// can verify the full GitHub install/update lifecycle without touching the network.
pub trait GitHubHttpClient {
    fn get(&self, url: &str, token: Option<&str>) -> Result<GitHubHttpResponse, String>;
}

pub struct ReqwestGitHubClient {
    client: reqwest::Client,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Drop for ReqwestGitHubClient {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            rt.shutdown_background();
        }
    }
}

impl ReqwestGitHubClient {
    pub fn new() -> Result<Self, String> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("Failed to start async runtime: {error}"))?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| format!("Failed to construct GitHub HTTP client: {error}"))?;
        Ok(Self {
            client,
            runtime: Some(runtime),
        })
    }

    fn fetch_blocking(&self, url: &str, token: Option<&str>) -> Result<GitHubHttpResponse, String> {
        self.runtime
            .as_ref()
            .expect("runtime alive before drop")
            .block_on(async {
                let mut request = self
                    .client
                    .get(url)
                    .header("User-Agent", "prism-vesicle")
                    .header("Accept", "application/vnd.github+json");
                if let Some(token) = token.filter(|t| !t.is_empty()) {
                    request = request.bearer_auth(token);
                }
                let response = request
                    .send()
                    .await
                    .map_err(|error| format!("GitHub request failed: {error}"))?;
                let status = response.status().as_u16();
                let body = response
                    .bytes()
                    .await
                    .map_err(|error| format!("Failed to read GitHub response body: {error}"))?
                    .to_vec();
                Ok(GitHubHttpResponse { status, body })
            })
    }
}

impl GitHubHttpClient for ReqwestGitHubClient {
    fn get(&self, url: &str, token: Option<&str>) -> Result<GitHubHttpResponse, String> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return thread::scope(|scope| {
                scope
                    .spawn(|| self.fetch_blocking(url, token))
                    .join()
                    .map_err(|_| "GitHub HTTP worker thread panicked.".to_owned())?
            });
        }
        self.fetch_blocking(url, token)
    }
}

/// A source string is remote when it carries an http(s) scheme or SSH `git@` form.
pub fn is_remote_source(source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("git@")
        && let Some((host, _)) = rest.split_once(':')
    {
        return !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    }
    false
}

/// Parse a GitHub URL (`https://`, `ssh://git@`, `git@`) into owner, repo, and
/// optional `/tree/<ref>/<subpath>`.
pub fn parse_github_url(url: &str) -> Result<GitHubSource, String> {
    let trimmed = url.trim().trim_end_matches('/');
    let rest = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com/"))
        .or_else(|| trimmed.strip_prefix("ssh://git@github.com:"))
        .or_else(|| trimmed.strip_prefix("git@github.com:"))
        .or_else(|| trimmed.strip_prefix("git@github.com/"))
        .ok_or_else(|| format!("Not a recognized GitHub repository URL: {url}"))?;

    let mut parts = rest.splitn(3, '/');
    let owner = parts.next().unwrap_or_default();
    let raw_repo = parts.next().unwrap_or_default();
    let tail = parts.next();

    if owner.is_empty() || raw_repo.is_empty() {
        return Err(format!("Could not read owner/repository from: {url}"));
    }
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if repo.is_empty() {
        return Err(format!("Could not read owner/repository from: {url}"));
    }

    let (git_ref, subpath) = match tail {
        None => (None, None),
        Some(tail) => {
            let Some(after_tree) = tail.strip_prefix("tree/") else {
                return Err(format!("Not a recognized GitHub repository URL: {url}"));
            };
            if after_tree.is_empty() {
                return Err(format!("Not a recognized GitHub repository URL: {url}"));
            }
            match after_tree.split_once('/') {
                Some((r, sub)) if !r.is_empty() && !sub.is_empty() => {
                    (Some(r.to_owned()), Some(sub.to_owned()))
                }
                Some(_) => {
                    return Err(format!("Not a recognized GitHub repository URL: {url}"));
                }
                None => (Some(after_tree.to_owned()), None),
            }
        }
    };

    Ok(GitHubSource {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        git_ref,
        subpath,
    })
}

/// Install Skill(s) from a GitHub repository URL by resolving the ref to an
/// immutable 40-char commit SHA, downloading the tarball, extracting with `tar`
/// under a filtered environment & bounded timeout, and installing snapshots.
pub fn install_from_github(
    url: &str,
    user_config_dir: &Path,
    options: &InstallSourceOptions,
    client: &dyn GitHubHttpClient,
) -> Result<Vec<SkillProvenance>, String> {
    let parsed = parse_github_url(url)?;
    let token_from_env = env::var("GITHUB_TOKEN").ok();
    let token = options
        .github_token
        .as_deref()
        .or(token_from_env.as_deref());

    let resolved = resolve_ref_and_subpath(&parsed, options, client, token)?;
    if !is_commit_sha(&resolved.commit) {
        return Err("GitHub did not return a valid 40-character commit SHA.".into());
    }
    let tarball =
        download_github_tarball(&parsed.owner, &parsed.repo, &resolved.commit, client, token)?;

    let scratch =
        TempDir::with_prefix("vesicle-skill-github-").map_err(|error| error.to_string())?;
    let extracted = scratch.path().join("extracted");
    fs::create_dir_all(&extracted).map_err(|error| error.to_string())?;

    extract_tarball(&tarball, &extracted)?;
    let extracted_root = single_top_level_dir(&extracted)?;
    let source_root = rename_root_for_skill(&extracted, &extracted_root)?;
    let shape = detect_skill_repo(&source_root, None)?;

    let effective_options = InstallSourceOptions {
        path: options.path.clone().or(resolved.subpath),
        ..options.clone()
    };
    let selections = select_skill_roots(&shape, &effective_options)?;
    let mut results = Vec::with_capacity(selections.len());
    for skill_root in selections {
        let source_directory = resolve_skill_root(&source_root, &skill_root);
        let install_opts = InstallSnapshotOptions {
            source_directory: &source_directory,
            version: None,
            source_kind: SkillSourceKind::Github,
            source_identity: Some(format!("{}/{}", parsed.owner, parsed.repo)),
            requested_ref: Some(resolved.git_ref.clone()),
            resolved_commit: Some(resolved.commit.clone()),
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

struct ResolvedRef {
    git_ref: String,
    commit: String,
    subpath: Option<String>,
}

fn resolve_ref_and_subpath(
    parsed: &GitHubSource,
    options: &InstallSourceOptions,
    client: &dyn GitHubHttpClient,
    token: Option<&str>,
) -> Result<ResolvedRef, String> {
    if let Some(explicit_ref) = options.git_ref.as_deref() {
        let commit =
            resolve_github_commit(&parsed.owner, &parsed.repo, explicit_ref, client, token)?;
        return Ok(ResolvedRef {
            git_ref: explicit_ref.to_owned(),
            commit,
            subpath: parsed.subpath.clone(),
        });
    }

    let mut segments = Vec::new();
    if let Some(ref_head) = &parsed.git_ref {
        segments.push(ref_head.as_str());
        if let Some(sub) = &parsed.subpath {
            segments.extend(sub.split('/'));
        }
    }

    if segments.is_empty() {
        let branch = resolve_default_branch(&parsed.owner, &parsed.repo, client, token)?;
        let commit = resolve_github_commit(&parsed.owner, &parsed.repo, &branch, client, token)?;
        return Ok(ResolvedRef {
            git_ref: branch,
            commit,
            subpath: None,
        });
    }

    for count in (1..=segments.len()).rev() {
        let candidate_ref = segments[..count].join("/");
        if let Some(commit) =
            try_resolve_github_commit(&parsed.owner, &parsed.repo, &candidate_ref, client, token)?
        {
            let subpath = (count < segments.len()).then(|| segments[count..].join("/"));
            return Ok(ResolvedRef {
                git_ref: candidate_ref,
                commit,
                subpath,
            });
        }
    }
    Err(format!(
        "GitHub could not resolve ref \"{}\" in {}/{}.",
        segments.join("/"),
        parsed.owner,
        parsed.repo
    ))
}

fn resolve_default_branch(
    owner: &str,
    repo: &str,
    client: &dyn GitHubHttpClient,
    token: Option<&str>,
) -> Result<String, String> {
    let url = format!("https://api.github.com/repos/{owner}/{repo}");
    let response = client.get(&url, token)?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "GitHub API could not read repository {owner}/{repo} (HTTP {}).",
            response.status
        ));
    }
    let data: Value = serde_json::from_slice(&response.body)
        .map_err(|error| format!("Invalid GitHub repository response: {error}"))?;
    data.get("default_branch")
        .and_then(Value::as_str)
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("GitHub did not return a default branch for {owner}/{repo}."))
}

fn resolve_github_commit(
    owner: &str,
    repo: &str,
    git_ref: &str,
    client: &dyn GitHubHttpClient,
    token: Option<&str>,
) -> Result<String, String> {
    let encoded = percent_encode_segment(git_ref);
    let url = format!("https://api.github.com/repos/{owner}/{repo}/commits/{encoded}");
    let response = client.get(&url, token)?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "GitHub could not resolve ref \"{git_ref}\" (HTTP {}).",
            response.status
        ));
    }
    let data: Value = serde_json::from_slice(&response.body)
        .map_err(|error| format!("Invalid GitHub commit response: {error}"))?;
    data.get("sha")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "GitHub commit response is missing a SHA.".into())
}

fn try_resolve_github_commit(
    owner: &str,
    repo: &str,
    git_ref: &str,
    client: &dyn GitHubHttpClient,
    token: Option<&str>,
) -> Result<Option<String>, String> {
    let encoded = percent_encode_segment(git_ref);
    let url = format!("https://api.github.com/repos/{owner}/{repo}/commits/{encoded}");
    let response = client.get(&url, token)?;
    if response.status == 404 {
        return Ok(None);
    }
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "GitHub could not resolve ref \"{git_ref}\" (HTTP {}).",
            response.status
        ));
    }
    let data: Value = serde_json::from_slice(&response.body)
        .map_err(|error| format!("Invalid GitHub commit response: {error}"))?;
    data.get("sha")
        .and_then(Value::as_str)
        .map(|sha| Some(sha.to_owned()))
        .ok_or_else(|| "GitHub commit response is missing a SHA.".into())
}

fn download_github_tarball(
    owner: &str,
    repo: &str,
    sha: &str,
    client: &dyn GitHubHttpClient,
    token: Option<&str>,
) -> Result<Vec<u8>, String> {
    let url = format!("https://codeload.github.com/{owner}/{repo}/tar.gz/{sha}");
    let response = client.get(&url, token)?;
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "GitHub download failed (HTTP {}).",
            response.status
        ));
    }
    Ok(response.body)
}

/// Extract a gzipped tar archive through the system `tar` under a filtered
/// environment, bounded timeout, and truncated output capture.
pub fn extract_tarball(tar_gz: &[u8], dest: &Path) -> Result<(), String> {
    let archive_dir =
        TempDir::with_prefix("vesicle-github-archive-").map_err(|error| error.to_string())?;
    let archive = archive_dir.path().join("archive.tar.gz");
    fs::write(&archive, tar_gz).map_err(|error| error.to_string())?;
    let argv = vec![
        "tar".into(),
        "--no-same-owner".into(),
        "-xzf".into(),
        archive.to_string_lossy().into_owned(),
        "-C".into(),
        dest.to_string_lossy().into_owned(),
    ];
    let run_tar = || -> Result<vesicle_process::runtime::ProcessExecutionResult, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        runtime.block_on(execute_process_argv(
            dest,
            &argv,
            DEFAULT_PROCESS_TIMEOUT_MS,
            ProcessOptions {
                env: Some(build_process_environment(env::vars_os())),
                ..ProcessOptions::default()
            },
        ))
    };
    let execution = if tokio::runtime::Handle::try_current().is_ok() {
        thread::scope(|scope| {
            scope
                .spawn(run_tar)
                .join()
                .map_err(|_| "tar extraction worker thread panicked.".to_owned())?
        })?
    } else {
        run_tar()?
    };
    if execution.timed_out {
        return Err(
            "tar extraction timed out; the archive may be hostile or the disk slow.".into(),
        );
    }
    if execution.exit_code != Some(0) {
        let stderr = execution.output.stderr.trim();
        let detail = if stderr.is_empty() {
            format!(
                "exit code {}",
                execution
                    .exit_code
                    .map_or_else(|| "unknown".into(), |code| code.to_string())
            )
        } else {
            stderr.to_owned()
        };
        return Err(format!("tar extraction failed: {detail}"));
    }
    Ok(())
}

fn single_top_level_dir(directory: &Path) -> Result<PathBuf, String> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(directory)
        .map_err(|error| error.to_string())?
        .flatten()
    {
        let path = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.is_dir()
            && !is_symlink_or_reparse(&meta)
        {
            dirs.push(path);
        }
    }
    if dirs.len() == 1 {
        Ok(dirs.remove(0))
    } else {
        Err("GitHub archive did not extract to a single top-level directory.".into())
    }
}

fn rename_root_for_skill(extracted: &Path, extracted_root: &Path) -> Result<PathBuf, String> {
    let current = extracted_root
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let desired = read_root_skill_name(extracted_root).unwrap_or_else(|| current.to_owned());
    if desired == current {
        return Ok(extracted_root.to_path_buf());
    }
    let target = extracted.join(&desired);
    fs::rename(extracted_root, &target).map_err(|error| error.to_string())?;
    Ok(target)
}

fn read_root_skill_name(root: &Path) -> Option<String> {
    let skill_path = root.join(SKILL_FILE_NAME);
    let meta = fs::symlink_metadata(&skill_path).ok()?;
    if is_symlink_or_reparse(&meta) || !meta.is_file() {
        return None;
    }
    let raw = fs::read(&skill_path).ok()?;
    let stripped = raw.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&raw);
    let content = std::str::from_utf8(stripped).ok()?;
    match parse_skill_markdown(content, None) {
        ParseSkillResult::Ok(parsed) if is_valid_skill_name(&parsed.metadata.name) => {
            Some(parsed.metadata.name)
        }
        _ => None,
    }
}

fn is_commit_sha(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn percent_encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
