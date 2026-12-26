//! `vesicle-rust-dev skills` CLI subcommand dispatcher covering inventory,
//! draft validation/publication, authoring, enable/disable, template copy, and
//! Skill Store lifecycle (`install`, `update`, `rollback`, `uninstall`).

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

use serde_json::{Value, json};
use vesicle_config::user_directory;
use vesicle_skills::{
    CreateSkillOptions, CreateSkillScope, DraftDiagnostic, InstallSourceOptions, LoadSkillOptions,
    LoadedSkill, ResolveFilesystemSkillsOptions, SKILL_DRAFT_SCHEMA, SkillDiagnostic,
    SkillDiagnosticKind, SkillDraftError, SkillDraftInspection, SkillDraftPublication,
    SkillDraftTarget, SkillMetadata, SkillScope, assert_safe_relative_path, create_skill,
    inspect_skill_draft, install_from_source, load_skill, locale_compare, project_disabled_path,
    publish_skill_draft, read_active_index, read_disabled_names, read_provenance,
    resolve_filesystem_skills, resolve_skill_file, rollback_skill, set_disabled, set_skill_enabled,
    skill_store_directory, uninstall_skill, update_skill, user_disabled_path,
};
use vesicle_tools::roots::PROJECT_CONTENT_ROOTS;

const DEV_USAGE: &str = "Usage:
  vesicle-rust-dev skills list [--json]
  vesicle-rust-dev skills validate <skill-directory> [--draft --json [--quiet-success]]
  vesicle-rust-dev skills publish-draft <draft-directory> --target project|installed --json
  vesicle-rust-dev skills inspect <name> [--json]
  vesicle-rust-dev skills create <name> [--scope user|project] [--force]
  vesicle-rust-dev skills enable <name>
  vesicle-rust-dev skills disable <name>
  vesicle-rust-dev skills copy-template <skill-name> <resource-path> <dest-path>
  vesicle-rust-dev skills install <path-or-url> [--ref <ref>] [--path <root>] [--all] [--include-worktree]
  vesicle-rust-dev skills update <name>
  vesicle-rust-dev skills rollback <name>
  vesicle-rust-dev skills uninstall <name>";

const PRODUCT_USAGE: &str = "Usage:
  vesicle skills list [--json]
  vesicle skills validate <skill-directory> [--draft --json [--quiet-success]]
  vesicle skills publish-draft <draft-directory> --target project|installed --json
  vesicle skills inspect <name> [--json]
  vesicle skills create <name> [--scope user|project] [--force]
  vesicle skills enable <name>
  vesicle skills disable <name>
  vesicle skills copy-template <skill-name> <resource-path> <dest-path>
  vesicle skills install <path-or-url> [--ref <ref>] [--path <root>] [--all] [--include-worktree]
  vesicle skills update <name>
  vesicle skills rollback <name>
  vesicle skills uninstall <name>";

pub(super) fn run(args: &[OsString]) -> ExitCode {
    run_with_usage(args, DEV_USAGE)
}

pub(super) fn run_for_product(args: &[OsString]) -> ExitCode {
    run_with_usage(args, PRODUCT_USAGE)
}

fn run_with_usage(args: &[OsString], usage: &str) -> ExitCode {
    let str_args: Vec<String> = match args
        .iter()
        .map(|arg| arg.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    {
        Some(list) => list,
        None => {
            eprintln!("Arguments must be valid UTF-8.");
            return ExitCode::FAILURE;
        }
    };

    let Some((command, rest)) = str_args.split_first() else {
        eprintln!("{usage}");
        return ExitCode::FAILURE;
    };

    match command.as_str() {
        "-h" | "--help" => {
            println!("{usage}");
            ExitCode::SUCCESS
        }
        "list" if rest.is_empty() => run_list(false),
        "list" if matches!(rest, [flag] if flag == "--json") => run_list(true),
        "validate" => run_validate(rest),
        "publish-draft" => run_publish_draft(rest),
        "inspect" if rest.len() == 1 && !rest[0].starts_with("--") => run_inspect(&rest[0], false),
        "inspect" if rest.len() == 2 && rest[1] == "--json" && !rest[0].starts_with("--") => {
            run_inspect(&rest[0], true)
        }
        "inspect" if rest.len() == 2 && rest[0] == "--json" && !rest[1].starts_with("--") => {
            run_inspect(&rest[1], true)
        }
        "install" if !rest.is_empty() => run_install(rest),
        "update" if rest.len() == 1 => run_update(&rest[0]),
        "rollback" if rest.len() == 1 => run_rollback(&rest[0]),
        "uninstall" if rest.len() == 1 => run_uninstall(&rest[0]),
        "create" if !rest.is_empty() => run_create(rest),
        "enable" if rest.len() == 1 => run_enable_disable(&rest[0], true),
        "disable" if rest.len() == 1 => run_enable_disable(&rest[0], false),
        "copy-template" if rest.len() >= 3 => run_copy_template(rest),
        _ => {
            eprintln!("{usage}");
            ExitCode::FAILURE
        }
    }
}

fn discover_cli_skills(project: &Path, user: &Path) -> vesicle_skills::FilesystemSkillInspection {
    let host_assets = crate::runtime_paths::resolve_host_assets_dir_opt();
    resolve_filesystem_skills(
        project,
        user,
        &ResolveFilesystemSkillsOptions {
            host_assets_directory: host_assets.as_deref(),
            ..ResolveFilesystemSkillsOptions::default()
        },
    )
}

fn dirs() -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    let project =
        env::current_dir().map_err(|error| format!("Project directory unavailable: {error}"))?;
    let user =
        user_directory().map_err(|code| format!("User configuration unavailable: {code}"))?;
    Ok((project, std::path::PathBuf::from(user)))
}

fn run_list(json_mode: bool) -> ExitCode {
    let (project, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let inspection = discover_cli_skills(&project, &user);
    let result = inspection.result;
    let shadowed = result
        .diagnostics
        .iter()
        .filter(|d| d.kind == SkillDiagnosticKind::Shadowed)
        .count();

    let (installed, installed_notice) = match list_installed_skills(&user) {
        Ok(views) => (views, String::new()),
        Err(error) => (Vec::new(), format!(" (installed unavailable: {error})")),
    };

    let user_disabled = read_disabled_names(&user_disabled_path(&user)).unwrap_or_default();
    let project_disabled =
        read_disabled_names(&project_disabled_path(&project)).unwrap_or_default();

    if json_mode {
        let skills_json: Vec<Value> = result
            .skills
            .iter()
            .map(|skill| {
                let description = skill
                    .parsed
                    .ok()
                    .map(|parsed| parsed.metadata.description.as_str())
                    .unwrap_or("");
                let disabled = match skill.scope {
                    SkillScope::User | SkillScope::Host => user_disabled.contains(&skill.name),
                    SkillScope::Project => project_disabled.contains(&skill.name),
                    _ => false,
                };
                json!({
                    "name": skill.name,
                    "scope": skill.scope.to_string(),
                    "path": skill.root_directory.display().to_string(),
                    "description": description,
                    "disabled": disabled,
                })
            })
            .collect();
        let invalid_json: Vec<Value> = result
            .invalid
            .iter()
            .map(|skill| {
                json!({
                    "name": skill.name,
                    "scope": skill.scope.to_string(),
                    "path": skill.root_directory.display().to_string(),
                    "message": skill.parsed.diagnostics().first().map(|d| d.message.as_str()).unwrap_or("invalid"),
                })
            })
            .collect();
        let installed_json: Vec<Value> = installed
            .iter()
            .map(|skill| {
                json!({
                    "name": skill.name,
                    "version": skill.version,
                    "enabled": skill.enabled,
                    "sourceKind": skill.source_kind,
                })
            })
            .collect();
        print_json(&json!({
            "skills": skills_json,
            "invalid": invalid_json,
            "shadowed": shadowed,
            "installed": installed_json,
        }));
        return ExitCode::SUCCESS;
    }

    println!("Prism Vesicle Skills");
    if result.skills.is_empty()
        && result.invalid.is_empty()
        && installed.is_empty()
        && installed_notice.is_empty()
    {
        println!("No skills discovered or installed.");
        return ExitCode::SUCCESS;
    }

    for skill in &result.skills {
        let description = skill
            .parsed
            .ok()
            .map(|parsed| parsed.metadata.description.as_str())
            .unwrap_or("");
        let is_disabled = match skill.scope {
            SkillScope::User | SkillScope::Host => user_disabled.contains(&skill.name),
            SkillScope::Project => project_disabled.contains(&skill.name),
            _ => false,
        };
        let flag = if is_disabled { " (disabled)" } else { "" };
        println!(
            "  {}  [{}]{flag}  {}",
            skill.name,
            skill.scope,
            truncate(description, 64)
        );
    }
    if !result.invalid.is_empty() {
        println!("Invalid:");
        for skill in &result.invalid {
            let message = skill
                .parsed
                .diagnostics()
                .first()
                .map(|d| d.message.as_str())
                .unwrap_or("invalid");
            println!("  {}  [{}]  {message}", skill.name, skill.scope);
        }
    }
    if shadowed > 0 {
        println!("Shadowed:");
        for diagnostic in &result.diagnostics {
            if diagnostic.kind == SkillDiagnosticKind::Shadowed {
                println!("  {}", diagnostic.message);
            }
        }
    }
    if !installed.is_empty() {
        println!("Installed:");
        for skill in &installed {
            let flag = if skill.enabled { "" } else { " (disabled)" };
            println!(
                "  {}  v{}{flag}  [{}]",
                skill.name, skill.version, skill.source_kind
            );
        }
    }
    println!(
        "Summary: {} valid, {} invalid, {shadowed} shadowed, {} installed{installed_notice}",
        result.skills.len(),
        result.invalid.len(),
        installed.len()
    );
    ExitCode::SUCCESS
}

fn run_inspect(name: &str, json_mode: bool) -> ExitCode {
    let (project, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let inspection = discover_cli_skills(&project, &user);
    let skill = inspection
        .result
        .skills
        .iter()
        .chain(inspection.result.invalid.iter())
        .find(|entry| entry.name == name);
    if let Some(skill) = skill {
        if json_mode {
            if let Some(parsed) = skill.parsed.ok() {
                let resources: Vec<Value> = parsed
                    .resources
                    .iter()
                    .map(|resource| {
                        json!({
                            "path": resource.path,
                            "kind": resource.kind.to_string(),
                            "bytes": resource.bytes,
                        })
                    })
                    .collect();
                print_json(&json!({
                    "name": skill.name,
                    "scope": skill.scope.to_string(),
                    "path": skill.root_directory.display().to_string(),
                    "description": parsed.metadata.description,
                    "resources": resources,
                    "valid": true,
                }));
                return ExitCode::SUCCESS;
            }
            print_json(&json!({
                "name": skill.name,
                "scope": skill.scope.to_string(),
                "path": skill.root_directory.display().to_string(),
                "valid": false,
                "diagnostics": skill.parsed.diagnostics().iter().map(|d| json!({
                    "kind": d.kind.to_string(),
                    "message": d.message,
                })).collect::<Vec<_>>(),
            }));
            return ExitCode::FAILURE;
        }
        println!("Name: {}", skill.name);
        println!("Scope: {}", skill.scope);
        println!("Path: {}", skill.root_directory.display());
        if let Some(parsed) = skill.parsed.ok() {
            println!("Description: {}", parsed.metadata.description);
            print_extra_metadata(&parsed.metadata);
            println!("Resources: {}", parsed.resources.len());
            for resource in parsed.resources.iter().take(20) {
                println!(
                    "  {}  ({}, {} bytes)",
                    resource.path, resource.kind, resource.bytes
                );
            }
            if parsed.resources.len() > 20 {
                println!("  …and {} more", parsed.resources.len() - 20);
            }
            print_diagnostics(&parsed.diagnostics);
            return ExitCode::SUCCESS;
        }
        print_diagnostics(skill.parsed.diagnostics());
        println!("INVALID");
        return ExitCode::FAILURE;
    }

    match read_active_index(&user) {
        Ok(index) => {
            if let Some(entry) = index.entries.iter().find(|item| item.name == name) {
                return print_installed_inspection(&user, &entry.name, &entry.version, json_mode);
            }
        }
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    }

    eprintln!(
        "No skill named \"{name}\" found in the host, harness, user, project, or installed scope."
    );
    ExitCode::FAILURE
}

fn run_validate(rest: &[String]) -> ExitCode {
    let mut directory: Option<&str> = None;
    let mut draft = false;
    let mut json_mode = false;
    let mut quiet_success = false;
    for arg in rest {
        match arg.as_str() {
            "--draft" => draft = true,
            "--json" => json_mode = true,
            "--quiet-success" => quiet_success = true,
            other if !other.starts_with("--") && directory.is_none() => directory = Some(other),
            other => {
                let message = format!("Unexpected argument: {other}");
                if json_mode {
                    let source = directory
                        .or_else(|| rest.first().map(String::as_str))
                        .unwrap_or("");
                    print_json(&draft_failure_envelope(
                        "validate",
                        source,
                        &message,
                        "invalid-arguments",
                        &[],
                    ));
                } else {
                    eprintln!("{message}");
                }
                return ExitCode::FAILURE;
            }
        }
    }
    let Some(directory) = directory else {
        let message =
            "Usage: vesicle skills validate <skill-directory> [--draft --json [--quiet-success]]";
        if json_mode {
            print_json(&draft_failure_envelope(
                "validate",
                "",
                message,
                "invalid-arguments",
                &[],
            ));
        } else {
            eprintln!("{message}");
        }
        return ExitCode::FAILURE;
    };
    if json_mode && !draft {
        print_json(&draft_failure_envelope(
            "validate",
            directory,
            "--json requires --draft for draft validation.",
            "invalid-arguments",
            &[],
        ));
        return ExitCode::FAILURE;
    }
    if draft && !json_mode {
        eprintln!("--draft requires --json for structured output.");
        return ExitCode::FAILURE;
    }
    if quiet_success && !(draft && json_mode) {
        eprintln!("--quiet-success requires --draft --json.");
        return ExitCode::FAILURE;
    }

    if draft {
        let project = match env::current_dir() {
            Ok(dir) => dir,
            Err(_) => {
                print_json(&draft_failure_envelope(
                    "validate",
                    directory,
                    "Project root is not accessible.",
                    "draft-unavailable",
                    &[],
                ));
                return ExitCode::FAILURE;
            }
        };
        return match inspect_skill_draft(&project, directory) {
            Ok(inspection) => {
                if !quiet_success {
                    print_json(&draft_validation_envelope(&inspection));
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                print_json(&draft_failure_from_error("validate", directory, &error));
                ExitCode::FAILURE
            }
        };
    }

    let resolved = std::path::absolute(Path::new(directory))
        .unwrap_or_else(|_| Path::new(directory).to_path_buf());
    let loaded = load_skill(&resolved, SkillScope::User, LoadSkillOptions::default());
    println!("Prism Vesicle Skill Validation");
    println!("Path: {directory}");
    if let Some(parsed) = loaded.parsed.ok() {
        println!("Name: {}", parsed.metadata.name);
        println!("Description: {}", parsed.metadata.description);
        print_extra_metadata(&parsed.metadata);
        print_diagnostics(&parsed.diagnostics);
        println!("Resources: {}", parsed.resources.len());
        println!("OK");
        ExitCode::SUCCESS
    } else {
        println!("Name: {}", loaded.name);
        print_diagnostics(loaded.parsed.diagnostics());
        println!("INVALID");
        ExitCode::FAILURE
    }
}

fn run_publish_draft(rest: &[String]) -> ExitCode {
    let mut directory: Option<&str> = None;
    let mut target: Option<&str> = None;
    let mut json_mode = false;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--json" => {
                if json_mode {
                    print_json(&draft_failure_envelope(
                        "publish",
                        directory.unwrap_or(""),
                        "Duplicate argument: --json",
                        "invalid-arguments",
                        &[],
                    ));
                    return ExitCode::FAILURE;
                }
                json_mode = true;
            }
            "--target" => {
                if target.is_some() {
                    print_json(&draft_failure_envelope(
                        "publish",
                        directory.unwrap_or(""),
                        "Duplicate argument: --target",
                        "invalid-arguments",
                        &[],
                    ));
                    return ExitCode::FAILURE;
                }
                let Some(val) = rest.get(index + 1).filter(|v| !v.starts_with("--")) else {
                    print_json(&draft_failure_envelope(
                        "publish",
                        directory.unwrap_or(""),
                        "--target requires a value.",
                        "invalid-arguments",
                        &[],
                    ));
                    return ExitCode::FAILURE;
                };
                target = Some(val.as_str());
                index += 1;
            }
            other if !other.starts_with("--") && directory.is_none() => directory = Some(other),
            other => {
                print_json(&draft_failure_envelope(
                    "publish",
                    directory.unwrap_or(""),
                    &format!("Unexpected argument: {other}"),
                    "invalid-arguments",
                    &[],
                ));
                return ExitCode::FAILURE;
            }
        }
        index += 1;
    }

    let Some(directory) = directory else {
        print_json(&draft_failure_envelope(
            "publish",
            "",
            "Usage: vesicle skills publish-draft <draft-directory> --target project|installed --json",
            "invalid-arguments",
            &[],
        ));
        return ExitCode::FAILURE;
    };
    let target = match target {
        Some("project") => SkillDraftTarget::Project,
        Some("installed") => SkillDraftTarget::Installed,
        Some(other) => {
            print_json(&draft_failure_envelope(
                "publish",
                directory,
                &format!("--target must be \"project\" or \"installed\", got \"{other}\"."),
                "invalid-arguments",
                &[],
            ));
            return ExitCode::FAILURE;
        }
        None => {
            print_json(&draft_failure_envelope(
                "publish",
                directory,
                "Missing required --target project|installed.",
                "invalid-arguments",
                &[],
            ));
            return ExitCode::FAILURE;
        }
    };
    if !json_mode {
        print_json(&draft_failure_envelope(
            "publish",
            directory,
            "publish-draft requires --json for structured output.",
            "invalid-arguments",
            &[],
        ));
        return ExitCode::FAILURE;
    }

    let (project, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            print_json(&draft_failure_envelope(
                "publish",
                directory,
                &message,
                "publication-failed",
                &[],
            ));
            return ExitCode::FAILURE;
        }
    };
    match publish_skill_draft(&project, &user, directory, target) {
        Ok(publication) => {
            print_json(&draft_publication_envelope(&publication));
            ExitCode::SUCCESS
        }
        Err(error) => {
            print_json(&draft_failure_from_error("publish", directory, &error));
            ExitCode::FAILURE
        }
    }
}

fn run_create(rest: &[String]) -> ExitCode {
    let mut name: Option<&str> = None;
    let mut scope = CreateSkillScope::User;
    let mut force = false;
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--force" => force = true,
            "--scope" => {
                let value = rest.get(index + 1).map(String::as_str);
                match value {
                    Some("user") => scope = CreateSkillScope::User,
                    Some("project") => scope = CreateSkillScope::Project,
                    other => {
                        eprintln!(
                            "--scope must be \"user\" or \"project\", got \"{}\".",
                            other.unwrap_or("")
                        );
                        return ExitCode::FAILURE;
                    }
                }
                index += 1;
            }
            other if !other.starts_with("--") && name.is_none() => name = Some(other),
            other => {
                eprintln!("Unexpected argument: {other}");
                return ExitCode::FAILURE;
            }
        }
        index += 1;
    }
    let Some(name) = name else {
        eprintln!("Usage: vesicle skills create <name> [--scope user|project] [--force]");
        return ExitCode::FAILURE;
    };
    let (project, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match create_skill(name, &project, &user, CreateSkillOptions { scope, force }) {
        Ok(result) => {
            if let Some(backup) = &result.backup_path {
                println!("Backed up existing skill to {}.", backup.display());
            }
            println!(
                "Created {} [{}] at {}.",
                result.name,
                result.scope,
                result.root.display()
            );
            println!(
                "Edit SKILL.md to add instructions, then run: vesicle skills validate {}",
                result.root.display()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_enable_disable(name: &str, enabled: bool) -> ExitCode {
    let action = if enabled { "Enabled" } else { "Disabled" };
    let (project, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let inspection = discover_cli_skills(&project, &user);
    let discovered = inspection
        .result
        .skills
        .iter()
        .chain(inspection.result.invalid.iter())
        .find(|skill| skill.name == name);
    if let Some(discovered) = discovered {
        if discovered.scope == SkillScope::Harness {
            eprintln!(
                "Harness-scope skill \"{name}\" cannot be disabled; it is part of the verified Harness baseline."
            );
            return ExitCode::FAILURE;
        }
        let path = if discovered.scope == SkillScope::Project {
            project_disabled_path(&project)
        } else {
            user_disabled_path(&user)
        };
        return match set_disabled(&path, name, !enabled) {
            Ok(()) => {
                println!("{action} {}-scope skill \"{name}\".", discovered.scope);
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }

    match read_active_index(&user) {
        Ok(index) if index.entries.iter().any(|entry| entry.name == name) => {
            match set_skill_enabled(&user, name, enabled) {
                Ok(()) => {
                    println!("{action} installed skill \"{name}\".");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::FAILURE
                }
            }
        }
        Ok(_) => {
            eprintln!("No skill named \"{name}\" found in any scope.");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_copy_template(rest: &[String]) -> ExitCode {
    let (Some(skill_name), Some(resource_path), Some(dest_path)) =
        (rest.first(), rest.get(1), rest.get(2))
    else {
        eprintln!("Usage: vesicle skills copy-template <skill-name> <resource-path> <dest-path>");
        return ExitCode::FAILURE;
    };
    if let Err(error) = assert_safe_relative_path(resource_path) {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    let normalized_dest = dest_path.replace('\\', "/");
    let dest_root = normalized_dest.split('/').next().unwrap_or_default();
    if !PROJECT_CONTENT_ROOTS.contains(&dest_root) {
        eprintln!(
            "Destination must be under an approved content root ({}). Got: \"{dest_root}\".",
            PROJECT_CONTENT_ROOTS.join(", ")
        );
        return ExitCode::FAILURE;
    }
    if normalized_dest.contains("..") {
        eprintln!("Destination must not contain \"..\".");
        return ExitCode::FAILURE;
    }

    let (project, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let Some(skill) = resolve_skill_by_name(&project, &user, skill_name) else {
        eprintln!("No skill named \"{skill_name}\" found in any scope.");
        return ExitCode::FAILURE;
    };
    let source_absolute = match resolve_skill_file(&skill, resource_path) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let mut dest_absolute = project.clone();
    for segment in normalized_dest.split('/') {
        if !segment.is_empty() {
            dest_absolute.push(segment);
        }
    }
    if let Some(parent) = dest_absolute.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    if let Err(error) = fs::copy(&source_absolute, &dest_absolute) {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    println!("Copied {skill_name}/{resource_path} -> {normalized_dest}");
    ExitCode::SUCCESS
}

fn run_install(rest: &[String]) -> ExitCode {
    let mut source: Option<&str> = None;
    let mut options = InstallSourceOptions::default();
    let mut index = 0;
    while index < rest.len() {
        match rest[index].as_str() {
            "--all" => options.all = true,
            "--include-worktree" => options.include_worktree = true,
            "--ref" => {
                let Some(val) = rest.get(index + 1) else {
                    eprintln!("--ref requires a value.");
                    return ExitCode::FAILURE;
                };
                options.git_ref = Some(val.clone());
                index += 1;
            }
            "--path" => {
                let Some(val) = rest.get(index + 1) else {
                    eprintln!("--path requires a value.");
                    return ExitCode::FAILURE;
                };
                options.path = Some(val.clone());
                index += 1;
            }
            other if !other.starts_with("--") && source.is_none() => source = Some(other),
            other => {
                eprintln!("Unexpected argument: {other}");
                return ExitCode::FAILURE;
            }
        }
        index += 1;
    }
    let Some(source) = source else {
        eprintln!(
            "Usage: vesicle skills install <path-or-url> [--ref <ref>] [--path <root>] [--all] [--include-worktree]"
        );
        return ExitCode::FAILURE;
    };
    let (_, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match install_from_source(source, &user, &options, None) {
        Ok(results) => {
            for provenance in &results {
                let origin = provenance
                    .source_identity
                    .as_deref()
                    .unwrap_or("local directory");
                let root = if provenance.skill_root != "." {
                    format!(" (root: {})", provenance.skill_root)
                } else {
                    String::new()
                };
                println!(
                    "Installed {} {} [{}] from {origin}{root}.",
                    provenance.name, provenance.version, provenance.source_kind
                );
            }
            println!("{} skill(s) installed.", results.len());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_update(name: &str) -> ExitCode {
    let (_, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match update_skill(name, &user, None, None) {
        Ok(result) => {
            if !result.changed {
                println!(
                    "{name} {} is already up to date.",
                    result.provenance.version
                );
            } else {
                println!(
                    "Updated {name}: {} -> {}.",
                    result.previous_version.as_deref().unwrap_or("unknown"),
                    result.provenance.version
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_rollback(name: &str) -> ExitCode {
    let (_, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match rollback_skill(&user, name) {
        Ok(version) => {
            println!("Rolled back {name} to {version}.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run_uninstall(name: &str) -> ExitCode {
    let (_, user) = match dirs() {
        Ok(paths) => paths,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    match uninstall_skill(&user, name) {
        Ok(()) => {
            println!("Uninstalled {name}.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

struct InstalledSkillView {
    name: String,
    version: String,
    enabled: bool,
    source_kind: String,
}

fn list_installed_skills(user: &Path) -> Result<Vec<InstalledSkillView>, String> {
    let index = read_active_index(user).map_err(|error| error.message)?;
    let mut views = Vec::with_capacity(index.entries.len());
    for entry in index.entries {
        let source_kind = read_provenance(user, &entry.name, &entry.version)
            .ok()
            .flatten()
            .map(|p| p.source_kind.as_str().to_owned())
            .unwrap_or_else(|| "unknown".to_owned());
        views.push(InstalledSkillView {
            name: entry.name,
            version: entry.version,
            enabled: entry.enabled,
            source_kind,
        });
    }
    views.sort_by(|left, right| locale_compare(&left.name, &right.name));
    Ok(views)
}

fn print_installed_inspection(user: &Path, name: &str, version: &str, json_mode: bool) -> ExitCode {
    let provenance = match read_provenance(user, name, version) {
        Ok(Some(provenance)) => provenance,
        _ => {
            eprintln!("Installed metadata for \"{name}\" is missing.");
            return ExitCode::FAILURE;
        }
    };
    if json_mode {
        print_json(&json!({
            "name": provenance.name,
            "scope": "installed",
            "version": provenance.version,
            "source": provenance.source_kind.as_str(),
            "sourceIdentity": provenance.source_identity,
            "requestedRef": provenance.requested_ref,
            "resolvedCommit": provenance.resolved_commit,
            "dirtySource": provenance.dirty_source,
            "skillRoot": provenance.skill_root,
            "bundleSha256": provenance.bundle_sha256,
            "files": provenance.file_inventory.len(),
        }));
        return ExitCode::SUCCESS;
    }
    println!("Name: {}", provenance.name);
    println!("Scope: installed");
    println!("Version: {}", provenance.version);
    println!("Source: {}", provenance.source_kind);
    if let Some(identity) = &provenance.source_identity {
        println!("Source identity: {identity}");
    }
    if let Some(requested_ref) = &provenance.requested_ref {
        println!("Requested ref: {requested_ref}");
    }
    if let Some(resolved_commit) = &provenance.resolved_commit {
        println!("Resolved commit: {resolved_commit}");
    }
    if provenance.dirty_source == Some(true) {
        println!("Dirty source: true (snapshot includes uncommitted changes)");
    }
    println!("Skill root: {}", provenance.skill_root);
    println!("Bundle SHA-256: {}", provenance.bundle_sha256);
    println!("Files: {}", provenance.file_inventory.len());
    ExitCode::SUCCESS
}

fn resolve_skill_by_name(project: &Path, user: &Path, name: &str) -> Option<LoadedSkill> {
    let inspection = discover_cli_skills(project, user);
    if let Some(discovered) = inspection
        .result
        .skills
        .into_iter()
        .find(|skill| skill.name == name)
    {
        return Some(discovered);
    }
    let index = read_active_index(user).ok()?;
    let entry = index
        .entries
        .into_iter()
        .find(|item| item.name == name && item.enabled)?;
    let root = skill_store_directory(user).join(name).join(&entry.version);
    let loaded = load_skill(
        &root,
        SkillScope::Installed,
        LoadSkillOptions {
            skill_file_name: None,
            expected_name: Some(name),
        },
    );
    loaded.parsed.is_ok().then_some(loaded)
}

fn print_extra_metadata(metadata: &SkillMetadata) {
    if let Some(license) = &metadata.license {
        println!("License: {license}");
    }
    if let Some(compatibility) = &metadata.compatibility {
        println!("Compatibility: {compatibility}");
    }
    if let Some(map) = &metadata.metadata
        && !map.is_empty()
    {
        println!("Metadata:");
        for (key, value) in map {
            println!("  {key}: {value}");
        }
    }
    if !metadata.unknown_fields.is_empty() {
        println!("Unsupported fields: {}", metadata.unknown_fields.join(", "));
    }
}

fn print_diagnostics(diagnostics: &[SkillDiagnostic]) {
    if diagnostics.is_empty() {
        println!("Diagnostics: none");
        return;
    }
    println!("Diagnostics:");
    for diagnostic in diagnostics {
        println!("  [{}] {}", diagnostic.kind, diagnostic.message);
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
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

fn draft_validation_envelope(inspection: &SkillDraftInspection) -> Value {
    json!({
        "schema": SKILL_DRAFT_SCHEMA,
        "operation": "validate",
        "ok": true,
        "name": inspection.name,
        "source": inspection.source,
        "bundleSha256": inspection.bundle_sha256,
        "version": inspection.version,
        "fileCount": inspection.file_count,
        "diagnostics": inspection.diagnostics,
        "draftRetained": true,
        "currentSessionCatalogChanged": false,
        "catalogRefresh": "new-session-required",
    })
}

fn draft_publication_envelope(publication: &SkillDraftPublication) -> Value {
    json!({
        "schema": publication.schema,
        "operation": "publish",
        "ok": true,
        "name": publication.name,
        "source": publication.source,
        "target": publication.target,
        "destination": publication.destination,
        "bundleSha256": publication.bundle_sha256,
        "version": publication.version,
        "fileCount": publication.file_count,
        "diagnostics": [],
        "draftRetained": true,
        "currentSessionCatalogChanged": false,
        "catalogRefresh": "new-session-required",
    })
}

fn draft_failure_envelope(
    operation: &str,
    source: &str,
    message: &str,
    code: &str,
    diagnostics: &[DraftDiagnostic],
) -> Value {
    let mut all = vec![json!({"code": code, "message": message})];
    for diag in diagnostics {
        all.push(json!({"code": diag.code, "message": diag.message}));
    }
    json!({
        "schema": SKILL_DRAFT_SCHEMA,
        "operation": operation,
        "ok": false,
        "source": source,
        "diagnostics": all,
        "draftRetained": true,
        "currentSessionCatalogChanged": false,
        "catalogRefresh": "new-session-required",
    })
}

fn draft_failure_from_error(operation: &str, source: &str, error: &SkillDraftError) -> Value {
    draft_failure_envelope(
        operation,
        source,
        &error.message,
        error.code.as_str(),
        &error.diagnostics,
    )
}

fn print_json(value: &Value) {
    let _ = writeln!(io::stdout().lock(), "{value}");
}
