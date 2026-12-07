use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Read},
    path::Path,
};

use serde::Serialize;
use serde_json::Value;
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_instructions::{
    InstructionEngine, InstructionRoots, execute_instruction_tool, generate_project_instructions,
    resolve_effective_selection, scan_project,
};
use vesicle_session::SessionError;
use vesicle_validators::{artifact_entry, load_artifact_preview, scan_artifacts, validate_content};

type Output = Result<Value, SessionError>;
pub(super) const USAGE: &str = "Usage: vesicle-rust-dev instructions read|update --json ARGS [--active-engine ID]\n       vesicle-rust-dev instructions resolve --engine ID\n       vesicle-rust-dev instructions init [--force] [notes] --draft-file FILE\n       vesicle-rust-dev instructions init --scan\n       vesicle-rust-dev artifact list | preview PATH [--validate] | validate PATH\n       vesicle-rust-dev validate --validators LIST [--file FILE | --text TEXT]\n";

pub(super) fn run(command: &str, args: &[OsString]) -> Output {
    let args = args
        .iter()
        .map(|arg| arg.to_str().ok_or_else(usage))
        .collect::<Result<Vec<_>, _>>()?;
    if command == "validate" {
        return validate(&args);
    }
    let project = env::current_dir()
        .map_err(|err| SessionError::new("workbench.project_unavailable", err.to_string()))?;
    if command == "artifact" && args == ["list"] {
        return output(scan_artifacts(&project));
    }
    let user = vesicle_config::user_directory().map_err(|code| SessionError::new(code, code))?;
    let user = Path::new(&user);
    match command {
        "instructions" => instructions(
            InstructionRoots {
                user,
                project: &project,
            },
            &args,
        ),
        "artifact" => artifact(&project, user, &args),
        _ => Err(usage()),
    }
}

fn instructions(roots: InstructionRoots<'_>, args: &[&str]) -> Output {
    match args {
        ["resolve", "--engine", name] => output(resolve_effective_selection(roots, engine(name)?)),
        [action @ ("read" | "update"), "--json", arguments, rest @ ..] => {
            let active = match rest {
                [] => None,
                ["--active-engine", name] => Some(engine(name)?),
                _ => return Err(usage()),
            };
            let stdin_args;
            let arguments = if *arguments == "-" {
                stdin_args = read_stdin("instructions.read_failed")?;
                stdin_args.as_str()
            } else {
                *arguments
            };
            output(execute_instruction_tool(
                &format!("{action}_instructions"),
                arguments,
                roots,
                active,
            ))
        }
        ["init", "--scan"] => output(scan_project(roots.project)),
        ["init", rest @ ..] => {
            let mut force = false;
            let mut notes = Vec::new();
            let mut draft = None;
            let mut rest = rest.iter().copied();
            while let Some(arg) = rest.next() {
                match arg {
                    "--force" => force = true,
                    "--draft-file" if draft.is_none() => {
                        draft = Some(rest.next().ok_or_else(usage)?)
                    }
                    value if !value.starts_with("--") => notes.push(value),
                    _ => return Err(usage()),
                }
            }
            let draft = draft.ok_or_else(usage)?;
            let result =
                generate_project_instructions(roots.project, force, Some(&notes.join(" ")), |_| {
                    fs::read_to_string(draft).map_err(|err| err.to_string())
                })
                .map_err(|message| SessionError::new("instructions.init_failed", message))?;
            output(result)
        }
        _ => Err(usage()),
    }
}

fn artifact(project: &Path, user: &Path, args: &[&str]) -> Output {
    let (path, validate, validation_only) = match args {
        ["preview", path] => (*path, false, false),
        ["preview", path, "--validate"] => (*path, true, false),
        ["validate", path] => (*path, true, true),
        _ => return Err(usage()),
    };
    let failure = |message| SessionError::new("artifact.preview_failed", message);
    let artifact = if let Ok(index) = path.parse::<usize>() {
        let mut entries = scan_artifacts(project);
        if index == 0 || index > entries.len() {
            return Err(failure("Artifact index is out of range.".into()));
        }
        entries.remove(index - 1)
    } else {
        artifact_entry(project, path).map_err(failure)?
    };
    let bundle = bundled_root().map_err(|code| SessionError::new(code, code))?;
    let selection =
        load_selection(project, user, &bundle).map_err(|code| SessionError::new(code, code))?;
    let preview = load_artifact_preview(
        project,
        &AssetStack::new(&selection, project, user, &bundle),
        artifact,
        validate,
    )
    .map_err(failure)?;
    if validation_only {
        output(preview.validation)
    } else {
        output(preview)
    }
}

fn validate(args: &[&str]) -> Output {
    let ["--validators", list, input @ ..] = args else {
        return Err(usage());
    };
    let names = list
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    let read_error = |err: io::Error| SessionError::new("validate.read_failed", err.to_string());
    let content = match input {
        ["--text", text] => (*text).into(),
        ["--file", path] => fs::read_to_string(path).map_err(read_error)?,
        [] => read_stdin("validate.read_failed")?,
        _ => return Err(usage()),
    };
    output(
        validate_content(&names, &content)
            .map_err(|message| SessionError::new("validate.unknown_validator", message))?,
    )
}

fn read_stdin(code: &'static str) -> Result<String, SessionError> {
    let mut content = String::new();
    io::stdin()
        .read_to_string(&mut content)
        .map_err(|err| SessionError::new(code, err.to_string()))?;
    Ok(content)
}

fn engine(name: &str) -> Result<InstructionEngine, SessionError> {
    InstructionEngine::active(name).ok_or_else(|| {
        SessionError::new(
            "instructions.unknown_engine",
            format!("Unknown engine \"{name}\"."),
        )
    })
}

fn output(value: impl Serialize) -> Output {
    serde_json::to_value(value)
        .map_err(|err| SessionError::new("workbench.output_failed", err.to_string()))
}

fn usage() -> SessionError {
    SessionError::new("workbench.invalid_arguments", USAGE)
}
