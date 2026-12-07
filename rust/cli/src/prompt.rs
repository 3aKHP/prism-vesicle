use std::{collections::BTreeSet, env, ffi::OsString, fmt::Write, path::Path};

use serde_json::Value;
use vesicle_config::{Dotenv, PermissionSettings, permission_settings, user_directory};
use vesicle_harness::{
    AssetStack, EngineProfile, bundled_root, load_selection, parse_engine_profile,
};
use vesicle_instructions::{
    EffectiveInstructionSelection, INSTRUCTION_COMBINED_BUDGET_BYTES, InstructionEngine,
    InstructionRoots, compose_project_state_block, compose_system_prompt_with_instructions,
};
use vesicle_session::InspectError;

use crate::doctor::{config_error, error};

pub(super) mod catalog;

const PROMPT_LIMIT: usize = 4 * 1024 * 1024;
const PROFILE_LIMIT: usize = 128 * 1024;
const MAX_SECTIONS: usize = 256;
const USAGE: &str = "Usage: vesicle-rust-dev prompt dump|shape --engine ID\nEngines: etl, runtime, evaluate, weaver, weaver-orch, dyad, stage\n";

pub(super) fn run(args: &[OsString]) -> Result<String, InspectError> {
    let mut args = args.iter();
    let mut shape = match args.next().and_then(|arg| arg.to_str()) {
        Some("dump") => false,
        Some("shape") => true,
        Some("-h" | "--help") => return Ok(USAGE.into()),
        _ => return Err(error("prompt.invalid_arguments")),
    };
    let mut engine = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--engine" | "-e") => engine = args.next().and_then(|arg| arg.to_str()),
            Some("--shape" | "-s") => shape = true,
            Some("--help" | "-h") => return Ok(USAGE.into()),
            _ => return Err(error("prompt.invalid_arguments")),
        }
    }
    let engine = engine.ok_or_else(|| error("prompt.engine_required"))?;
    let active = InstructionEngine::active(engine).ok_or_else(|| error("prompt.unknown_engine"))?;
    let project = env::current_dir().map_err(|_| error("harness.project_unavailable"))?;
    let user = user_directory().map_err(error)?;
    let user = Path::new(&user);
    let bundle = bundled_root().map_err(error)?;
    let selected = load_selection(&project, user, &bundle).map_err(error)?;
    let stack = AssetStack::new(&selected, &project, user, &bundle);
    let (profile, initial, summaries) = load_engine_prompt(&stack, engine)?;
    let roots = InstructionRoots {
        user,
        project: &project,
    };
    let (mut composed, instructions) =
        compose_system_prompt_with_instructions(&initial, roots, active);
    let instruction_shape = instruction_shape(&instructions);
    let skill_catalog = catalog::resolve(engine, &stack, &project, user, &bundle, None);
    let project_state = if profile
        .default_tools
        .iter()
        .any(|tool| tool == "list_directory")
    {
        compose_project_state_block(&project, &stack)
    } else {
        String::new()
    };
    for block in [&skill_catalog.block, &project_state] {
        if !block.is_empty() {
            composed.push_str("\n\n");
            composed.push_str(block);
        }
    }
    let permissions = permission_settings().map_err(config_error)?;
    let dotenv = Dotenv::load().map_err(config_error)?;
    let tools = tools(
        &profile,
        Some(&permissions),
        ToolSurface {
            vision: true,
            tavily: dotenv.effective_value("TAVILY_API_KEY").is_some(),
            builtin_search: false,
            skills: skill_catalog.count != 0,
        },
    );
    let mut output = if shape {
        String::new()
    } else {
        "=== Prism Vesicle Prompt Dump ===\n".into()
    };
    let _ = writeln!(
        output,
        "Engine: {engine} ({})\nProtocol: {}",
        profile.display_name, profile.protocol_version
    );
    let chars = composed.chars().count();
    let tool_summary = format!("Model-visible tools: {}", tools.join(", "));
    let gates = format!("Stop gates: {}", join_or_none(&profile.stop_gates));
    let validators = format!("Validators: {}", join_or_none(&profile.validators));
    if shape {
        let _ = writeln!(
            output,
            "System prompt length: {chars} chars ({} bytes)\nSections: {}",
            composed.len(),
            summaries.len()
        );
        for summary in &summaries {
            let _ = writeln!(output, "  - {summary}");
        }
        output.push_str(&instruction_shape);
        output.push_str(&skill_catalog.shape());
        ledger(&stack, engine, &mut output);
        let _ = writeln!(
            output,
            "{tool_summary}\n{gates}\n{validators}\nState roots: {}",
            profile.state_roots.join(", ")
        );
    } else {
        let _ = writeln!(output, "{tool_summary}\n{gates}\n{validators}");
        output.push_str(&skill_catalog.shape());
        output.push_str("\n=== Sections ===\n");
        for summary in &summaries {
            let _ = writeln!(output, "--- {summary} ---");
        }
        output.push_str(&instruction_shape);
        ledger(&stack, engine, &mut output);
        let _ = writeln!(
            output,
            "\n=== Composed System Prompt ===\n{composed}\n\n=== End (length: {chars} chars) ==="
        );
    }
    Ok(output)
}

pub(super) fn load_engine_prompt(
    stack: &AssetStack<'_>,
    engine: &str,
) -> Result<(EngineProfile, String, Vec<String>), InspectError> {
    let profile = stack
        .read_bounded(
            &format!("assets/engines/{engine}.profile.yaml"),
            PROFILE_LIMIT,
        )
        .map_err(error)?;
    let profile = parse_engine_profile(&profile.content, engine).map_err(error)?;
    if profile.system_prompt.len() > MAX_SECTIONS {
        return Err(error("prompt.too_many_sections"));
    }
    let mut summaries = Vec::new();
    let mut blocks = Vec::new();
    let mut bytes = 0;
    for path in &profile.system_prompt {
        let resolved = stack
            .read_bounded(path, PROMPT_LIMIT - bytes)
            .map_err(|code| {
                error(if code == "harness.inventory_limit" {
                    "prompt.too_large"
                } else {
                    code
                })
            })?;
        bytes += resolved.content.len();
        let text =
            std::str::from_utf8(&resolved.content).map_err(|_| error("prompt.invalid_utf8"))?;
        let logical = path.replace('\\', "/");
        summaries.push(format!(
            "{logical} [{}] ({} chars, {} bytes)",
            resolved.source.label(),
            text.chars().count(),
            text.len()
        ));
        let text = text.trim_matches(prompt_space);
        if !text.is_empty() {
            blocks.push(text.to_owned());
        }
    }
    Ok((profile, blocks.join("\n\n"), summaries))
}

pub(super) const AGENT_TOOLS: [&str; 5] = [
    "spawn_agent",
    "list_agents",
    "send_message",
    "interrupt_agent",
    "wait_agent",
];

pub(super) struct ToolSurface {
    pub vision: bool,
    pub tavily: bool,
    pub builtin_search: bool,
    pub skills: bool,
}

pub(super) fn tools<'a>(
    profile: &'a EngineProfile,
    permissions: Option<&PermissionSettings>,
    surface: ToolSurface,
) -> Vec<&'a str> {
    if profile.id == "stage" {
        return Vec::new();
    }
    let shell = permissions.is_some_and(|permissions| permissions.shell_exec);
    let shell_exec =
        permissions.is_some_and(|permissions| permissions.shell_exec && permissions.available);
    let mut seen = BTreeSet::new();
    let mut names = Vec::new();
    let mut push = |name: &'a str| {
        if seen.insert(name) {
            names.push(name);
        }
    };
    for tool in &profile.default_tools {
        let name = tool.as_str();
        let skip = match name {
            "config.load"
            | "prompt.load"
            | "session.write"
            | "activate_skill"
            | "read_skill_resource"
            | "run_skill_script" => true,
            "view_image" => !surface.vision,
            "shell_exec" => !shell_exec,
            "shell_output" | "shell_stop" => !shell,
            "web_search" => !surface.tavily || surface.builtin_search,
            "web_fetch" | "web_map" | "web_crawl" | "web_research" => !surface.tavily,
            _ => false,
        };
        if !skip {
            push(name);
        }
    }
    if !profile.stop_gates.is_empty() {
        push("request_confirmation");
    }
    for name in [
        "ask_user_question",
        "request_engine_switch",
        "read_instructions",
        "update_instructions",
    ] {
        push(name);
    }
    if surface.skills {
        for name in ["activate_skill", "read_skill_resource", "run_skill_script"] {
            push(name);
        }
    }
    if shell {
        if shell_exec {
            push("shell_exec");
        }
        push("shell_output");
        push("shell_stop");
    }
    for name in AGENT_TOOLS {
        push(name);
    }
    names
}

fn instruction_shape(selection: &EffectiveInstructionSelection) -> String {
    let mut description = "Persistent instructions:\n".to_owned();
    if selection.files().next().is_none() && selection.diagnostics.is_empty() {
        description.push_str("  (none)\n");
        return description;
    }
    for file in selection.files() {
        let scope = file.target.scope;
        let override_text = if file.target.engine != InstructionEngine::All {
            format!(", engine override {}", file.target.engine)
        } else {
            String::new()
        };
        let empty = if file.empty { ", empty override" } else { "" };
        let _ = writeln!(
            description,
            "  - {} [{scope}{override_text}] ({} bytes{empty}, sha256 {})",
            file.logical_name,
            file.bytes,
            &file.sha256[..8]
        );
    }
    let _ = writeln!(
        description,
        "Persistent instruction budget: {} / {INSTRUCTION_COMBINED_BUDGET_BYTES} bytes",
        selection.combined_bytes
    );
    for diagnostic in &selection.diagnostics {
        let _ = writeln!(
            description,
            "  ! {} [{}]: {} — {}",
            diagnostic.logical_name, diagnostic.target.scope, diagnostic.kind, diagnostic.message
        );
    }
    description
}

fn ledger(stack: &AssetStack<'_>, engine: &str, output: &mut String) {
    let Ok(asset) = stack.read_bounded("assets/prompt-context-ledger.json", PROFILE_LIMIT) else {
        return;
    };
    let Ok(ledger) = serde_json::from_slice::<Value>(&asset.content) else {
        return;
    };
    let entry = &ledger["engines"][engine];
    let (Some(budget), Some(remaining)) = (
        entry["budgetCharacters"].as_u64(),
        entry["remainingCharacters"].as_u64(),
    ) else {
        return;
    };
    let _ = writeln!(
        output,
        "Static Harness asset limit: {budget} chars; unallocated static asset budget: {remaining} chars"
    );
    if engine == "stage" {
        output.push_str("Stage runtime context is excluded: /stage adds frozen Module A system text and Module B assistant history; the static asset limit never blocks the assembled request.\n");
    }
}

fn join_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "(none)".into()
    } else {
        values.join(", ")
    }
}

fn prompt_space(character: char) -> bool {
    character == '\u{feff}' || character.is_whitespace() && character != '\u{85}'
}

pub(super) fn hex_sha256(hash: impl IntoIterator<Item = u8>) -> String {
    let mut text = String::with_capacity(64);
    for value in hash {
        let _ = write!(text, "{value:02x}");
    }
    text
}
