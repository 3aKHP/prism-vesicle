use std::collections::{HashMap, HashSet};

use serde_json::json;
use vesicle_agent_loop::{
    executor::filesystem_tool_definitions,
    provider::{FunctionDefinition, ToolDefinition},
};

/// Interactive, recursive SubAgent, instruction, and process tools that a child
/// SubAgent may NEVER declare or inherit. Preserves the no-recursion boundary.
pub const UNSUPPORTED_CHILD_TOOL_NAMES: [&str; 13] = [
    "request_confirmation",
    "request_engine_switch",
    "ask_user_question",
    "read_instructions",
    "update_instructions",
    "spawn_agent",
    "list_agents",
    "send_message",
    "interrupt_agent",
    "wait_agent",
    "shell_exec",
    "shell_output",
    "shell_stop",
];

pub fn is_unsupported_child_tool(name: &str) -> bool {
    UNSUPPORTED_CHILD_TOOL_NAMES.contains(&name)
}

/// Host web tool definitions matching the guarded Vesicle host web surface so
/// bundled profiles such as `research` resolve cleanly; Slice 9 overrides
/// definitions and execution through `ChildExtraToolExecutor`.
pub fn host_web_tool_definitions() -> Vec<ToolDefinition> {
    let def =
        |name: &str, description: &str, parameters: serde_json::Value| ToolDefinition::Function {
            function: FunctionDefinition {
                name: name.into(),
                description: description.into(),
                parameters,
            },
        };
    vec![
        def(
            "web_search",
            "Search the web for external information and citations.",
            json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"],
                "additionalProperties": true
            }),
        ),
        def(
            "web_fetch",
            "Fetch and extract readable content from one web URL.",
            json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"],
                "additionalProperties": true
            }),
        ),
        def(
            "web_map",
            "Discover URLs on a website.",
            json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"],
                "additionalProperties": true
            }),
        ),
        def(
            "web_crawl",
            "Crawl pages starting from a root URL.",
            json!({
                "type": "object",
                "properties": { "url": { "type": "string" } },
                "required": ["url"],
                "additionalProperties": true
            }),
        ),
        def(
            "web_research",
            "Run bounded multi-step web research with source citations.",
            json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"],
                "additionalProperties": true
            }),
        ),
    ]
}

/// Validate explicit child profile tool declarations against available tools.
/// Wildcard (`["*"]`) is allowed here and stripped of unsupported tools during resolution.
pub fn assert_child_tool_declaration(
    declared: &[String],
    available_names: &HashSet<&str>,
) -> Result<(), String> {
    if declared.first().map(String::as_str) == Some("*") {
        return Ok(());
    }
    for name in declared {
        if is_unsupported_child_tool(name) {
            return Err(format!(
                "Agent profile cannot use interactive or recursive tool \"{name}\"."
            ));
        }
        if !available_names.contains(name.as_str()) {
            return Err(format!("Agent profile declares unknown tool \"{name}\"."));
        }
    }
    Ok(())
}

/// Resolve the effective child tool definitions from the profile declaration,
/// parent tool surface, optional extra tool definitions (e.g. MCP/web), and
/// vision / built-in search gates.
pub fn resolve_child_tools(
    declared: &[String],
    parent_definitions: &[ToolDefinition],
    extra_definitions: &[ToolDefinition],
    vision_enabled: bool,
    built_in_search_enabled: bool,
) -> Result<Vec<ToolDefinition>, String> {
    let mut available: HashMap<String, ToolDefinition> = HashMap::new();
    for tool in filesystem_tool_definitions()
        .into_iter()
        .chain(host_web_tool_definitions())
        .chain(extra_definitions.iter().cloned())
        .chain(parent_definitions.iter().cloned())
    {
        let name = tool.name();
        if !is_unsupported_child_tool(name) {
            available.insert(name.to_owned(), tool);
        }
    }

    let available_names: HashSet<&str> = available.keys().map(String::as_str).collect();
    assert_child_tool_declaration(declared, &available_names)?;

    let mut seen = HashSet::new();
    let names: Vec<String> = if declared.first().map(String::as_str) == Some("*") {
        // `*` inherits the parent's effective work surface, excluding recursive
        // SubAgent controls and interactive/process tools.
        parent_definitions
            .iter()
            .map(|tool| tool.name().to_owned())
            .filter(|name| !is_unsupported_child_tool(name) && seen.insert(name.clone()))
            .collect()
    } else {
        declared
            .iter()
            .filter(|name| seen.insert((*name).clone()))
            .cloned()
            .collect()
    };

    let mut resolved = Vec::new();
    for name in names {
        if name == "view_image" && !vision_enabled {
            continue;
        }
        if name == "web_search" && built_in_search_enabled {
            continue;
        }
        if let Some(tool) = available.get(&name) {
            resolved.push(tool.clone());
        }
    }
    Ok(resolved)
}
