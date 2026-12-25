use std::{
    env,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vesicle_config::user_directory;
use vesicle_process::{
    runtime::{
        DEFAULT_PROCESS_TIMEOUT_MS, MAX_PROCESS_TIMEOUT_MS, ProcessCancellation, ProcessOptions,
        build_process_environment, execute_process_argv,
    },
    shell_profile::ProcessShellId,
};

use crate::{
    parser::sha256_hex,
    paths::{
        MAX_TEXT_REFERENCE_BYTES, assert_safe_relative_path, classify_resource, io_error_code,
        is_symlink_or_reparse, join_relative, utf8_safe_boundary,
    },
    runtime::{activation::ActivationRegistry, sources::ResolvedSkillCatalog},
    types::{LoadedSkill, SkillResourceKind, SkillToolEvent},
};

const POWERSHELL_FLAGS: [&str; 4] = ["-NoLogo", "-NoProfile", "-NonInteractive", "-File"];

pub const ENV_SELF_EXECUTABLE: &str = "VESICLE_SELF_EXECUTABLE";
pub const ENV_SELF_ENTRYPOINT: &str = "VESICLE_SELF_ENTRYPOINT";
pub const ENV_HOST_CONFIG_DIR: &str = "VESICLE_HOST_CONFIG_DIR";

/// Build Host-owned self-invocation environment variables for the Rust binary.
/// `VESICLE_SELF_ENTRYPOINT` is deliberately omitted so bundled wrappers invoke
/// `executable` directly with zero TypeScript / Bun fallback.
pub fn rust_self_invocation_env(
    executable: &Path,
    config_dir: Option<&Path>,
) -> Vec<(OsString, OsString)> {
    let mut vars = vec![(
        OsString::from(ENV_SELF_EXECUTABLE),
        executable.as_os_str().to_os_string(),
    )];
    if let Some(dir) = config_dir {
        vars.push((
            OsString::from(ENV_HOST_CONFIG_DIR),
            dir.as_os_str().to_os_string(),
        ));
    }
    vars
}

/// Build the default self-invocation environment for the running Rust host
/// (`env::current_exe()` and `vesicle_config::user_directory()`).
pub fn default_self_invocation_env() -> Vec<(OsString, OsString)> {
    let config_dir = user_directory().ok().map(PathBuf::from);
    if let Ok(exe) = env::current_exe() {
        return rust_self_invocation_env(&exe, config_dir.as_deref());
    }
    config_dir
        .map(|dir| vec![(OsString::from(ENV_HOST_CONFIG_DIR), dir.into_os_string())])
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivationBlockStatus {
    Activated,
    Reattached,
}

impl ActivationBlockStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Activated => "activated",
            Self::Reattached => "reattached",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillToolResult {
    pub call_id: String,
    pub name: String,
    pub ok: bool,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_event: Option<SkillToolEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_event: Option<Value>,
}

impl SkillToolResult {
    fn fail(call_id: &str, name: &str, content: impl Into<String>) -> Self {
        Self {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            ok: false,
            content: content.into(),
            skill_event: None,
            process_event: None,
        }
    }
}

pub struct SkillToolRuntimeOptions<'a> {
    pub catalog: Option<&'a ResolvedSkillCatalog>,
    pub activations: Option<&'a ActivationRegistry>,
    pub session_id: Option<&'a str>,
    pub cancellation: ProcessCancellation,
    /// Host-owned additional env vars injected into `run_skill_script` child
    /// processes (e.g. `VESICLE_SELF_EXECUTABLE`, `VESICLE_HOST_CONFIG_DIR`;
    /// `VESICLE_SELF_ENTRYPOINT` is omitted for Rust hosts).
    pub self_invocation_env: Vec<(OsString, OsString)>,
    /// Optional explicit base env override (defaults to filtered `env::vars_os()`).
    pub base_env: Option<Vec<(OsString, OsString)>>,
}

impl<'a> SkillToolRuntimeOptions<'a> {
    pub fn new(
        catalog: &'a ResolvedSkillCatalog,
        activations: &'a ActivationRegistry,
        session_id: &'a str,
    ) -> Self {
        Self {
            catalog: Some(catalog),
            activations: Some(activations),
            session_id: Some(session_id),
            cancellation: ProcessCancellation::default(),
            self_invocation_env: Vec::new(),
            base_env: None,
        }
    }

    pub fn unavailable() -> Self {
        Self {
            catalog: None,
            activations: None,
            session_id: None,
            cancellation: ProcessCancellation::default(),
            self_invocation_env: Vec::new(),
            base_env: None,
        }
    }
}

/// JSON schema tool definition for `activate_skill`.
pub fn create_activate_skill_tool_definition(names: &[String]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "activate_skill",
            "description": "Activate a Skill by injecting its exact instructions into the conversation as a tagged tool result. Activated Skill procedure is subordinate to Vesicle host rules, the active Engine/Harness contract, and the user's explicit request; it cannot add tools or change permissions. Use read_skill_resource for files bundled with an activated Skill. Bundled scripts run only via run_skill_script under the user's current permission mode. Activate a Skill only when its catalog description matches the user's task.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "enum": names,
                        "description": "Skill name from the available Skill catalog."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }
    })
}

/// JSON schema tool definition for `read_skill_resource`.
pub fn read_skill_resource_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "read_skill_resource",
            "description": "Read one file bundled with an already activated Skill (references, templates, assets, or script sources) as UTF-8 text. Paths are skill-relative and resolve inside the Skill's virtual root; absolute paths and .. are rejected. Content is capped at 256 KiB. The Skill must have been activated in this session via activate_skill.",
            "parameters": {
                "type": "object",
                "properties": {
                    "skill": { "type": "string", "description": "Activated Skill name." },
                    "path": { "type": "string", "description": "Skill-relative POSIX path, e.g. references/glossary.md." },
                    "startLine": { "type": "integer", "minimum": 1, "description": "Optional 1-based first line to return (inclusive)." },
                    "endLine": { "type": "integer", "minimum": 1, "description": "Optional 1-based last line to return (inclusive)." }
                },
                "required": ["skill", "path"],
                "additionalProperties": false
            }
        }
    })
}

/// JSON schema tool definition for `run_skill_script`.
pub fn run_skill_script_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "run_skill_script",
            "description": "Execute one script bundled under an activated Skill's scripts/ directory. The script runs as structured argv through the resolved interpreter (no shell) from the project root, with the current host user's process authority, environment filtering, timeout, and output caps. Every call is subject to the active Vesicle permission mode. Inspect the script source with read_skill_resource before running it.",
            "parameters": {
                "type": "object",
                "properties": {
                    "skill": { "type": "string", "description": "Activated Skill name." },
                    "path": { "type": "string", "description": "Skill-relative script path under scripts/." },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional arguments passed to the script verbatim (never through a shell)."
                    },
                    "timeoutMs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_PROCESS_TIMEOUT_MS,
                        "description": format!("Wall-clock timeout in milliseconds. Defaults to {DEFAULT_PROCESS_TIMEOUT_MS}.")
                    }
                },
                "required": ["skill", "path"],
                "additionalProperties": false
            }
        }
    })
}

/// Format the canonical tagged activation block shared by `activate_skill`,
/// host `/skill` activation, and compaction `skill-activation-reattach`.
pub fn format_skill_activation_block(skill: &LoadedSkill, status: ActivationBlockStatus) -> String {
    let parsed = skill.parsed.ok().expect("valid skill for activation block");
    let marker = format!(
        "[skill_activation name=\"{}\" scope=\"{}\" hash=\"{}\" status=\"{}\"]",
        skill.name,
        skill.scope,
        parsed.body_sha256,
        status.as_str()
    );
    if status == ActivationBlockStatus::Reattached {
        return format!("{marker}\n{}\n[/skill_activation]", parsed.body);
    }
    let mut sections = vec![
        marker,
        parsed.body.clone(),
        "[/skill_activation]".to_owned(),
        render_resource_list(skill),
    ];
    if !parsed.diagnostics.is_empty() {
        let diag_lines = parsed
            .diagnostics
            .iter()
            .map(|diagnostic| format!("- [{}] {}", diagnostic.kind, diagnostic.message))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("Diagnostics:\n{diag_lines}"));
    }
    sections.push(
        "Bundled scripts may inspect/read via read_skill_resource; execution only via run_skill_script under the user's current permission mode with the user's process authority. Skill procedure is subordinate to Vesicle host rules, the active Engine/Harness contract, and the user's explicit request."
            .to_owned(),
    );
    sections.join("\n")
}

fn render_resource_list(skill: &LoadedSkill) -> String {
    let Some(parsed) = skill.parsed.ok() else {
        return "Supporting resources: none.".to_owned();
    };
    if parsed.resources.is_empty() {
        return "Supporting resources: none.".to_owned();
    }
    let items = parsed
        .resources
        .iter()
        .map(|resource| {
            format!(
                "- {} ({}, {} bytes)",
                resource.path, resource.kind, resource.bytes
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Supporting resources (resolve with read_skill_resource inside the skill's virtual root):\n{items}"
    )
}

/// Shared activation gate: the catalog winner must exist, be valid, and be
/// currently active in `activations` for `session_id`.
pub fn resolve_active_skill<'a>(
    catalog: &'a ResolvedSkillCatalog,
    activations: &ActivationRegistry,
    session_id: &str,
    name: &str,
) -> Result<&'a LoadedSkill, String> {
    let Some(skill) = catalog.by_name.get(name).filter(|s| s.parsed.is_ok()) else {
        let available = if catalog.by_name.is_empty() {
            "(none)".to_owned()
        } else {
            catalog
                .by_name
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(format!(
            "Unknown skill \"{name}\". Available skills: {available}."
        ));
    };
    if activations.get(session_id, name).is_none() {
        return Err(format!(
            "Skill \"{name}\" is not active in this session; call activate_skill(\"{name}\") before using its resources or scripts."
        ));
    }
    Ok(skill)
}

/// Resolve a skill-relative path to a regular file inside the skill's virtual root.
/// Rejects traversal, backslashes, symlinks (on target or any ancestor), and escapes.
pub fn resolve_skill_file(skill: &LoadedSkill, rel_path: &str) -> Result<PathBuf, String> {
    assert_safe_relative_path(rel_path)?;

    let mut current = skill.root_directory.clone();
    for segment in rel_path.split('/') {
        current.push(segment);
        let meta = fs::symlink_metadata(&current).map_err(|_| {
            format!("Skill resource \"{rel_path}\" is not a regular file inside the skill's virtual root.")
        })?;
        if is_symlink_or_reparse(&meta) {
            return Err(format!(
                "Skill resource \"{rel_path}\" is not a regular file inside the skill's virtual root."
            ));
        }
    }

    let absolute_path = join_relative(&skill.root_directory, rel_path);
    let info = fs::symlink_metadata(&absolute_path).map_err(|_| {
        format!(
            "Skill resource \"{rel_path}\" is not a regular file inside the skill's virtual root."
        )
    })?;
    if is_symlink_or_reparse(&info) || !info.is_file() {
        return Err(format!(
            "Skill resource \"{rel_path}\" is not a regular file inside the skill's virtual root."
        ));
    }

    let real_file = fs::canonicalize(&absolute_path).map_err(|_| {
        format!("Skill resource \"{rel_path}\" escapes the skill's virtual root; refused.")
    })?;
    let real_root = fs::canonicalize(&skill.root_directory).map_err(|_| {
        format!("Skill resource \"{rel_path}\" escapes the skill's virtual root; refused.")
    })?;
    if !real_file.starts_with(&real_root) {
        return Err(format!(
            "Skill resource \"{rel_path}\" escapes the skill's virtual root; refused."
        ));
    }
    Ok(absolute_path)
}

/// Execute the `activate_skill` model-visible tool.
pub fn execute_activate_skill(
    call_id: &str,
    arguments_json: &str,
    options: &SkillToolRuntimeOptions<'_>,
) -> SkillToolResult {
    const TOOL: &str = "activate_skill";
    let (Some(catalog), Some(activations), Some(session_id)) =
        (options.catalog, options.activations, options.session_id)
    else {
        return SkillToolResult::fail(
            call_id,
            TOOL,
            format!("{TOOL} is unavailable: no Skill catalog is active in this session."),
        );
    };

    let args = match parse_args(TOOL, arguments_json, &["name"], &[]) {
        Ok(args) => args,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };
    let name = args["name"].as_str().expect("validated required string");

    let Some(skill) = catalog.by_name.get(name).filter(|s| s.parsed.is_ok()) else {
        let available = if catalog.by_name.is_empty() {
            "(none)".to_owned()
        } else {
            catalog
                .by_name
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        return SkillToolResult::fail(
            call_id,
            TOOL,
            format!("Unknown skill \"{name}\". Available skills: {available}."),
        );
    };
    let parsed = skill.parsed.ok().expect("validated parsed skill");
    let content_hash = parsed.body_sha256.clone();
    let already_active = activations.is_duplicate(session_id, &skill.name, &content_hash);

    let event = SkillToolEvent::SkillActivation {
        name: skill.name.clone(),
        scope: skill.scope,
        content_hash: content_hash.clone(),
        already_active,
        resources: parsed.resources.clone(),
        diagnostics: parsed.diagnostics.clone(),
    };

    if already_active {
        return SkillToolResult {
            call_id: call_id.to_owned(),
            name: TOOL.to_owned(),
            ok: true,
            content: format!(
                "[skill_activation name=\"{}\" scope=\"{}\" hash=\"{content_hash}\" status=\"already-active\"]\nSkill \"{}\" is already active with the same content; its instructions are not repeated.\n[/skill_activation]",
                skill.name, skill.scope, skill.name
            ),
            skill_event: Some(event),
            process_event: None,
        };
    }

    activations.record(session_id, &skill.name, &content_hash);
    SkillToolResult {
        call_id: call_id.to_owned(),
        name: TOOL.to_owned(),
        ok: true,
        content: format_skill_activation_block(skill, ActivationBlockStatus::Activated),
        skill_event: Some(event),
        process_event: None,
    }
}

/// Execute the `read_skill_resource` model-visible tool.
pub fn execute_read_skill_resource(
    call_id: &str,
    arguments_json: &str,
    options: &SkillToolRuntimeOptions<'_>,
) -> SkillToolResult {
    const TOOL: &str = "read_skill_resource";
    let (Some(catalog), Some(activations), Some(session_id)) =
        (options.catalog, options.activations, options.session_id)
    else {
        return SkillToolResult::fail(
            call_id,
            TOOL,
            format!("{TOOL} is unavailable: no Skill catalog is active in this session."),
        );
    };

    let args = match parse_args(
        TOOL,
        arguments_json,
        &["skill", "path"],
        &["startLine", "endLine"],
    ) {
        Ok(args) => args,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };
    let skill_name = args["skill"].as_str().expect("validated required string");
    let rel_path = args["path"].as_str().expect("validated required string");
    let (start_line, end_line) = match parse_line_range(TOOL, &args) {
        Ok(range) => range,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };

    let skill = match resolve_active_skill(catalog, activations, session_id, skill_name) {
        Ok(skill) => skill,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };
    let absolute_path = match resolve_skill_file(skill, rel_path) {
        Ok(path) => path,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };

    let raw = match fs::read(&absolute_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return SkillToolResult::fail(
                call_id,
                TOOL,
                format!(
                    "Skill resource \"{rel_path}\" could not be read ({}).",
                    io_error_code(&error)
                ),
            );
        }
    };

    let capped = raw.len() > MAX_TEXT_REFERENCE_BYTES;
    let kept = if capped {
        &raw[..utf8_safe_boundary(&raw, MAX_TEXT_REFERENCE_BYTES)]
    } else {
        &raw[..]
    };
    let text = match std::str::from_utf8(kept) {
        Ok(text) => text,
        Err(_) => {
            return SkillToolResult::fail(
                call_id,
                TOOL,
                format!(
                    "Skill resource \"{rel_path}\" is not valid UTF-8 text and cannot be read as a text resource. Binary assets are disclosed by activate_skill but are not readable through this tool."
                ),
            );
        }
    };

    let lines: Vec<&str> = text.split('\n').collect();
    let start = start_line.unwrap_or(1);
    let end = end_line.unwrap_or(lines.len());
    let start_idx = start.saturating_sub(1).min(lines.len());
    let end_idx = end.min(lines.len());
    let sliced = if start_idx < end_idx {
        lines[start_idx..end_idx].join("\n")
    } else {
        String::new()
    };

    let mut notes = Vec::new();
    if capped {
        notes.push(format!(
            "[truncated: resource exceeds the {MAX_TEXT_REFERENCE_BYTES}-byte text limit; only the first part is shown]"
        ));
    }
    if start > 1 || end < lines.len() {
        notes.push(format!(
            "[lines {start}-{} of {}]",
            end.min(lines.len()),
            lines.len()
        ));
    }

    let suffix = if notes.is_empty() {
        String::new()
    } else {
        format!("\n{}", notes.join("\n"))
    };
    let content = format!(
        "[skill_resource name=\"{}\" path=\"{rel_path}\"]\n{sliced}{suffix}",
        skill.name
    );

    SkillToolResult {
        call_id: call_id.to_owned(),
        name: TOOL.to_owned(),
        ok: true,
        content,
        skill_event: Some(SkillToolEvent::SkillResourceRead {
            name: skill.name.clone(),
            path: rel_path.to_owned(),
            bytes: raw.len() as u64,
            truncated: capped,
        }),
        process_event: None,
    }
}

/// Execute the `run_skill_script` model-visible tool via `vesicle_process::execute_process_argv`
/// (structured argv, no shell, independent of `shellExec`, with pre-execution hash verification).
pub async fn execute_run_skill_script(
    project_root: &Path,
    call_id: &str,
    arguments_json: &str,
    options: &SkillToolRuntimeOptions<'_>,
) -> SkillToolResult {
    const TOOL: &str = "run_skill_script";
    let (Some(catalog), Some(activations), Some(session_id)) =
        (options.catalog, options.activations, options.session_id)
    else {
        return SkillToolResult::fail(
            call_id,
            TOOL,
            format!("{TOOL} is unavailable: no Skill catalog is active in this session."),
        );
    };

    let args = match parse_args(
        TOOL,
        arguments_json,
        &["skill", "path"],
        &["args", "timeoutMs"],
    ) {
        Ok(args) => args,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };
    let skill_name = args["skill"].as_str().expect("validated required string");
    let rel_path = args["path"].as_str().expect("validated required string");

    let script_args = match args.get("args") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut parsed_args = Vec::with_capacity(items.len());
            for item in items {
                let Some(s) = item.as_str().filter(|s| !s.contains('\0')) else {
                    return SkillToolResult::fail(
                        call_id,
                        TOOL,
                        "run_skill_script args must be an array of strings without NUL bytes.",
                    );
                };
                parsed_args.push(s.to_owned());
            }
            parsed_args
        }
        Some(_) => {
            return SkillToolResult::fail(
                call_id,
                TOOL,
                "run_skill_script args must be an array of strings without NUL bytes.",
            );
        }
    };

    let timeout_ms: u32 = match args.get("timeoutMs") {
        None => DEFAULT_PROCESS_TIMEOUT_MS,
        Some(value) => match parse_positive_integer(value) {
            Some(n) if (1..=u64::from(MAX_PROCESS_TIMEOUT_MS)).contains(&n) => n as u32,
            _ => {
                return SkillToolResult::fail(
                    call_id,
                    TOOL,
                    format!(
                        "run_skill_script timeoutMs must be an integer from 1 to {MAX_PROCESS_TIMEOUT_MS}."
                    ),
                );
            }
        },
    };

    let skill = match resolve_active_skill(catalog, activations, session_id, skill_name) {
        Ok(skill) => skill,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };

    if let Err(message) = assert_safe_relative_path(rel_path) {
        return SkillToolResult::fail(call_id, TOOL, message);
    }
    if classify_resource(rel_path) != SkillResourceKind::Script {
        return SkillToolResult::fail(
            call_id,
            TOOL,
            format!(
                "Skill path \"{rel_path}\" is not a bundled script; only files under scripts/ can be executed. Read it with read_skill_resource instead."
            ),
        );
    }

    let absolute_path = match resolve_skill_file(skill, rel_path) {
        Ok(path) => path,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };

    let parsed = skill.parsed.ok().expect("validated active skill");
    let Some(expected_resource_hash) = parsed
        .resources
        .iter()
        .find(|resource| resource.path == rel_path)
        .map(|resource| resource.sha256.as_str())
    else {
        return SkillToolResult::fail(
            call_id,
            TOOL,
            format!(
                "Skill script \"{rel_path}\" has no catalog content hash; refresh the Skill catalog before executing it."
            ),
        );
    };

    let script_bytes = match fs::read(&absolute_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return SkillToolResult::fail(
                call_id,
                TOOL,
                format!(
                    "Unable to verify Skill script \"{rel_path}\" before execution: {}.",
                    io_error_code(&error)
                ),
            );
        }
    };
    let resource_hash = sha256_hex(&script_bytes);
    if resource_hash != expected_resource_hash {
        return SkillToolResult::fail(
            call_id,
            TOOL,
            format!(
                "Skill script \"{rel_path}\" changed after catalog discovery; refresh the Skill catalog before executing it. The script was not executed."
            ),
        );
    }

    let filtered_env = build_process_environment(
        options
            .base_env
            .clone()
            .unwrap_or_else(|| env::vars_os().collect()),
    );
    let extension = extension_of(rel_path);
    let interpreter = match resolve_script_interpreter(&extension, rel_path, &filtered_env) {
        Ok(interpreter) => interpreter,
        Err(message) => return SkillToolResult::fail(call_id, TOOL, message),
    };

    let provenance = SkillToolEvent::SkillScriptExec {
        name: skill.name.clone(),
        content_hash: parsed.body_sha256.clone(),
        resource_hash,
        path: rel_path.to_owned(),
        interpreter: interpreter.identity.clone(),
        args: script_args.clone(),
    };

    let mut display_tokens = Vec::with_capacity(2 + script_args.len());
    display_tokens.push(quote_display(&interpreter.identity));
    display_tokens.push(quote_display(&format!("{}/{rel_path}", skill.name)));
    for arg in &script_args {
        display_tokens.push(quote_display(arg));
    }
    let display = display_tokens.join(" ");

    let shell_id = match interpreter.identity.as_str() {
        "pwsh" => ProcessShellId::Powershell7.as_str(),
        "powershell-5.1" => ProcessShellId::WindowsPowershell51.as_str(),
        _ => ProcessShellId::PosixSh.as_str(),
    };

    let mut full_argv = interpreter.argv_prefix;
    full_argv.push(script_argv_path(&absolute_path));
    full_argv.extend(script_args);

    let call_cancellation = ProcessCancellation::default();
    let forward_child = call_cancellation.clone();
    let parent_cancellation = options.cancellation.clone();
    let cancel_forwarder = tokio::spawn(async move {
        parent_cancellation.cancelled().await;
        forward_child.cancel();
    });

    let additional_env = if options.self_invocation_env.is_empty() {
        default_self_invocation_env()
    } else {
        options.self_invocation_env.clone()
    };

    let exec_result = execute_process_argv(
        project_root,
        &full_argv,
        timeout_ms,
        ProcessOptions {
            cancellation: call_cancellation,
            env: Some(filtered_env),
            additional_env,
        },
    )
    .await;
    cancel_forwarder.abort();

    let result = match exec_result {
        Ok(result) => result,
        Err(error) => {
            return SkillToolResult::fail(
                call_id,
                TOOL,
                format!(
                    "Unable to start interpreter \"{}\": {error}",
                    interpreter.identity
                ),
            );
        }
    };

    let status = if result.timed_out {
        "timed_out"
    } else if result.aborted {
        "cancelled"
    } else if result.exit_code == Some(0) {
        "completed"
    } else {
        "failed"
    };

    let mut process_event = json!({
        "kind": "process_exec",
        "executionMode": "foreground",
        "status": status,
        "command": display,
        "cwd": ".",
        "shell": shell_id,
        "durationMs": result.duration_ms,
        "timedOut": result.timed_out,
        "aborted": result.aborted,
        "stdoutBytes": result.output.stdout_bytes,
        "stderrBytes": result.output.stderr_bytes,
        "stdoutTruncated": result.output.stdout_truncated,
        "stderrTruncated": result.output.stderr_truncated,
        "stdoutTail": result.output.stdout_tail,
        "stderrTail": result.output.stderr_tail,
    });
    if let Some(code) = result.exit_code {
        process_event["exitCode"] = json!(code);
    }

    let mut stdout_section = if result.output.stdout.is_empty() {
        "stdout: (empty)".to_owned()
    } else {
        format!("stdout:\n{}", result.output.stdout)
    };
    if result.output.stdout_truncated {
        stdout_section.push_str("\n[stdout truncated]");
    }
    let mut stderr_section = if result.output.stderr.is_empty() {
        "stderr: (empty)".to_owned()
    } else {
        format!("stderr:\n{}", result.output.stderr)
    };
    if result.output.stderr_truncated {
        stderr_section.push_str("\n[stderr truncated]");
    }

    let outcome = if result.timed_out {
        format!("Script timed out after {timeout_ms} ms and was stopped.")
    } else if result.aborted {
        "Script was cancelled.".to_owned()
    } else {
        let code = result
            .exit_code
            .map_or_else(|| "unknown".to_owned(), |c| c.to_string());
        format!("Exit code: {code} ({} ms).", result.duration_ms)
    };

    let header = format!(
        "[skill_script name=\"{}\" path=\"{rel_path}\" interpreter=\"{}\"]",
        skill.name, interpreter.identity
    );
    let ok = !result.timed_out && !result.aborted && result.exit_code == Some(0);

    SkillToolResult {
        call_id: call_id.to_owned(),
        name: TOOL.to_owned(),
        ok,
        content: format!("{header}\n\n{stdout_section}\n\n{stderr_section}\n\n{outcome}"),
        skill_event: Some(provenance),
        process_event: Some(process_event),
    }
}

#[cfg(windows)]
fn script_argv_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        stripped.to_owned()
    } else {
        raw.into_owned()
    }
}

#[cfg(not(windows))]
fn script_argv_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

struct ResolvedInterpreter {
    identity: String,
    argv_prefix: Vec<String>,
}

fn resolve_script_interpreter(
    extension: &str,
    rel_path: &str,
    filtered_env: &[(OsString, OsString)],
) -> Result<ResolvedInterpreter, String> {
    let simple = match extension {
        ".sh" => Some(("sh", "sh")),
        ".py" => Some(("python3", "python3")),
        ".js" | ".mjs" | ".cjs" => Some(("node", "node")),
        ".ts" => Some(("bun", "bun")),
        _ => None,
    };
    if let Some((identity, command)) = simple {
        if !command_on_path(command, filtered_env) {
            return Err(format!(
                "Interpreter \"{command}\" required by \"{rel_path}\" was not found on the process PATH; install it or ask the user how to proceed. The script was not executed."
            ));
        }
        return Ok(ResolvedInterpreter {
            identity: identity.to_owned(),
            argv_prefix: vec![command.to_owned()],
        });
    }

    if extension == ".ps1" {
        if cfg!(windows) {
            if let Some((identity, executable_path)) = resolve_windows_powershell(filtered_env) {
                let mut argv_prefix = vec![executable_path];
                argv_prefix.extend(POWERSHELL_FLAGS.iter().map(|flag| (*flag).to_owned()));
                return Ok(ResolvedInterpreter {
                    identity: identity.to_owned(),
                    argv_prefix,
                });
            }
            return Err(format!(
                "PowerShell 7 and Windows PowerShell 5.1 were not found; install one to run \"{rel_path}\". The script was not executed."
            ));
        }
        if find_command_on_path("pwsh", filtered_env).is_some() {
            let mut argv_prefix = vec!["pwsh".to_owned()];
            argv_prefix.extend(POWERSHELL_FLAGS.iter().map(|flag| (*flag).to_owned()));
            return Ok(ResolvedInterpreter {
                identity: "pwsh".to_owned(),
                argv_prefix,
            });
        }
        return Err(format!(
            "PowerShell (\"pwsh\") was not found on the process PATH; install it to run \"{rel_path}\". The script was not executed."
        ));
    }

    let shown = if extension.is_empty() {
        rel_path
    } else {
        extension
    };
    Err(format!(
        "No interpreter is known for \"{shown}\"; supported script extensions: .ps1, .sh, .py, .js, .mjs, .cjs, .ts."
    ))
}

fn resolve_windows_powershell(
    filtered_env: &[(OsString, OsString)],
) -> Option<(&'static str, String)> {
    let program_files = lookup_env_value(filtered_env, "ProgramFiles")
        .or_else(|| env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    let system_root = lookup_env_value(filtered_env, "SystemRoot")
        .or_else(|| lookup_env_value(filtered_env, "WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));

    let pwsh_candidates = [
        find_command_on_path("pwsh", filtered_env),
        Some(program_files.join(r"PowerShell\7\pwsh.exe")).filter(|p| is_executable_file(p)),
    ];
    if let Some(path) = pwsh_candidates.into_iter().flatten().next() {
        return Some(("pwsh", path.to_string_lossy().into_owned()));
    }

    let ps51_candidates = [
        find_command_on_path("powershell", filtered_env),
        Some(system_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
            .filter(|p| is_executable_file(p)),
    ];
    if let Some(path) = ps51_candidates.into_iter().flatten().next() {
        return Some(("powershell-5.1", path.to_string_lossy().into_owned()));
    }

    None
}

fn lookup_env_value(env_list: &[(OsString, OsString)], name: &str) -> Option<OsString> {
    env_list
        .iter()
        .rev()
        .find(|(key, _)| {
            if cfg!(windows) {
                key.to_str().is_some_and(|k| k.eq_ignore_ascii_case(name))
            } else {
                key == name
            }
        })
        .map(|(_, value)| value.clone())
}

fn command_on_path(command: &str, filtered_env: &[(OsString, OsString)]) -> bool {
    find_command_on_path(command, filtered_env).is_some()
}

fn find_command_on_path(command: &str, filtered_env: &[(OsString, OsString)]) -> Option<PathBuf> {
    let path_val = lookup_env_value(filtered_env, "PATH")?;

    for dir in env::split_paths(&path_val) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(command);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "com"] {
                let with_ext = candidate.with_extension(ext);
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn extension_of(rel_path: &str) -> String {
    let base = rel_path.rsplit('/').next().unwrap_or(rel_path);
    match base.rfind('.') {
        Some(dot) if dot > 0 => base[dot..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn quote_display(token: &str) -> String {
    if token
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
    {
        format!("\"{}\"", token.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        token.to_owned()
    }
}

fn parse_args(
    tool_name: &str,
    arguments_json: &str,
    required: &[&str],
    optional: &[&str],
) -> Result<serde_json::Map<String, Value>, String> {
    let raw = if arguments_json.is_empty() {
        "{}"
    } else {
        arguments_json
    };
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|_| format!("{tool_name} arguments must be valid JSON."))?;
    let Some(map) = parsed.as_object() else {
        return Err(format!("{tool_name} arguments must be an object."));
    };
    for key in required {
        if map
            .get(*key)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(format!(
                "{tool_name} requires a non-empty string \"{key}\"."
            ));
        }
    }
    for key in map.keys() {
        if !required.contains(&key.as_str()) && !optional.contains(&key.as_str()) {
            return Err(format!("{tool_name} does not accept argument \"{key}\"."));
        }
    }
    Ok(map.clone())
}

fn parse_line_range(
    tool_name: &str,
    args: &serde_json::Map<String, Value>,
) -> Result<(Option<usize>, Option<usize>), String> {
    let mut start = None;
    let mut end = None;
    for (key, slot) in [("startLine", &mut start), ("endLine", &mut end)] {
        let Some(value) = args.get(key) else {
            continue;
        };
        let Some(n) = parse_positive_integer(value) else {
            return Err(format!("{tool_name} {key} must be an integer ≥ 1."));
        };
        *slot = Some(usize::try_from(n).unwrap_or(usize::MAX));
    }
    if let (Some(s), Some(e)) = (start, end)
        && s > e
    {
        return Err(format!("{tool_name} startLine must be ≤ endLine."));
    }
    Ok((start, end))
}

fn parse_positive_integer(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return (n >= 1).then_some(n);
    }
    if let Some(f) = value.as_f64()
        && f.is_finite()
        && f >= 1.0
        && f.fract() == 0.0
    {
        return Some(f as u64);
    }
    None
}
