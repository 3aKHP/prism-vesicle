use std::{
    fs,
    path::{Path, PathBuf},
};

use tempfile::TempDir;
use vesicle_agent_loop::{
    executor::filesystem_tool_definitions,
    provider::{FunctionDefinition, MessageRole, ToolDefinition, VesicleMessage},
};
use vesicle_harness::{AssetStack, load_selection};
use vesicle_subagents::{
    AgentContextMode, AgentExecutionMode, HarnessAdapterErrorCategory,
    UNSUPPORTED_CHILD_TOOL_NAMES, agent_tool_definitions, bind_harness_delegation,
    compose_child_system_prompts, context_messages, list_agent_profiles, load_agent_profile,
    load_agent_system_prompt, load_harness_runtime_context, normalize_harness_adapter_error,
    resolve_child_tools,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn loads_all_bundled_and_host_profiles_and_honors_project_overrides() {
    let project = TempDir::new().unwrap();
    let user_cfg = TempDir::new().unwrap();
    let bundle = repo_root();

    let selection = load_selection(project.path(), user_cfg.path(), &bundle).unwrap();
    let assets = AssetStack::new(&selection, project.path(), user_cfg.path(), &bundle);

    let profiles = list_agent_profiles(&assets).unwrap();
    let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "chapter-reviewer",
            "continuity-editor",
            "explore",
            "general",
            "plan",
            "research",
            "reviewer",
            "scene-writer",
        ]
    );

    let explore = profiles.iter().find(|p| p.id == "explore").unwrap();
    assert_eq!(explore.context_mode, AgentContextMode::Fresh);
    assert_eq!(explore.default_mode, AgentExecutionMode::Background);
    assert_eq!(explore.asset.source, "host");

    let plan = load_agent_profile("plan", &assets).unwrap();
    assert!(
        load_agent_system_prompt(&plan, &assets)
            .unwrap()
            .contains("planning agent")
    );

    // Sparse custom project profile overrides and resolves through project layer.
    let agent_dir = project.path().join("assets").join("agents");
    let prompt_dir = project.path().join("assets").join("prompts").join("agents");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::create_dir_all(&prompt_dir).unwrap();
    fs::write(
        agent_dir.join("continuity.agent.yaml"),
        [
            "id: continuity",
            "displayName: Custom Continuity",
            "description: Check chapter continuity.",
            "systemPrompt:",
            "  - assets/prompts/agents/continuity.md",
            "tools:",
            "  - read_file",
            "contextMode: summary",
            "modelPolicy: inherit",
            "defaultMode: background",
            "maxTurns: 12",
            "",
        ]
        .join("\n"),
    )
    .unwrap();
    fs::write(prompt_dir.join("continuity.md"), "Check continuity.").unwrap();

    let custom = load_agent_profile("continuity", &assets).unwrap();
    assert_eq!(custom.asset.source, "project");
    assert_eq!(custom.tools, vec!["read_file"]);
    assert_eq!(custom.context_mode, AgentContextMode::Summary);
    assert_eq!(custom.max_turns, 12);
}

#[test]
fn rejects_prompt_paths_outside_agent_or_host_prompt_namespaces() {
    let project = TempDir::new().unwrap();
    let user_cfg = TempDir::new().unwrap();
    let bundle = repo_root();
    let agent_dir = project.path().join("assets").join("agents");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::write(
        agent_dir.join("bad.agent.yaml"),
        [
            "id: bad",
            "displayName: Bad",
            "description: Invalid prompt namespace.",
            "systemPrompt:",
            "  - assets/prompts/engines/etl.md",
            "tools:",
            "  - read_file",
            "contextMode: fresh",
            "modelPolicy: inherit",
            "defaultMode: foreground",
            "maxTurns: 1",
        ]
        .join("\n"),
    )
    .unwrap();

    let selection = load_selection(project.path(), user_cfg.path(), &bundle).unwrap();
    let assets = AssetStack::new(&selection, project.path(), user_cfg.path(), &bundle);
    let err = load_agent_profile("bad", &assets).unwrap_err();
    assert!(
        err.contains("must stay under assets/prompts/agents/"),
        "unexpected error: {err}"
    );
}

#[test]
fn enforces_harness_driver_delegation_contract_and_fixed_mode() {
    let project = TempDir::new().unwrap();
    let user_cfg = TempDir::new().unwrap();
    let bundle = repo_root();

    let selection = load_selection(project.path(), user_cfg.path(), &bundle).unwrap();
    let harness = load_harness_runtime_context(&selection).unwrap();

    let bound = bind_harness_delegation(&harness, "weaver-orch", "scene-writer", None).unwrap();
    assert_eq!(bound.id, "weaver-orch.scene-writer");
    assert_eq!(bound.mode, AgentExecutionMode::Foreground);
    assert_eq!(bound.retry_limit, 1);

    // Requesting background mode on a foreground-fixed delegation is rejected.
    let mode_err = bind_harness_delegation(
        &harness,
        "weaver-orch",
        "scene-writer",
        Some(AgentExecutionMode::Background),
    )
    .unwrap_err();
    assert_eq!(
        mode_err.category,
        HarnessAdapterErrorCategory::InvalidRequest
    );

    // Engine without declared delegation cannot delegate to Harness agents.
    let engine_err = bind_harness_delegation(&harness, "etl", "scene-writer", None).unwrap_err();
    assert_eq!(
        engine_err.category,
        HarnessAdapterErrorCategory::InvalidRequest
    );
}

#[test]
fn child_tool_scope_enforces_strict_no_recursion_and_capability_gates() {
    let mut parent_defs = filesystem_tool_definitions();
    parent_defs.extend(agent_tool_definitions());
    parent_defs.push(ToolDefinition::Function {
        function: FunctionDefinition {
            name: "shell_exec".into(),
            description: "Run shell command.".into(),
            parameters: serde_json::json!({"type": "object"}),
        },
    });
    let web_search = ToolDefinition::Function {
        function: FunctionDefinition {
            name: "web_search".into(),
            description: "Search web.".into(),
            parameters: serde_json::json!({"type": "object"}),
        },
    };

    // Wildcard inherits parent work tools while stripping every recursive/interactive/shell tool.
    let inherited = resolve_child_tools(&["*".into()], &parent_defs, &[], true, false).unwrap();
    let names: Vec<&str> = inherited.iter().map(ToolDefinition::name).collect();
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&"view_image"));
    for forbidden in UNSUPPORTED_CHILD_TOOL_NAMES {
        assert!(
            !names.contains(&forbidden),
            "wildcard child tools must never expose {forbidden}"
        );
    }

    // Explicit declaration of any recursive/interactive/shell tool is rejected.
    for forbidden in [
        "spawn_agent",
        "list_agents",
        "wait_agent",
        "shell_exec",
        "request_confirmation",
    ] {
        let err =
            resolve_child_tools(&[forbidden.into()], &parent_defs, &[], true, false).unwrap_err();
        assert!(
            err.contains("cannot use interactive or recursive tool"),
            "expected recursion guard error for {forbidden}, got: {err}"
        );
    }

    // Vision gate strips view_image when vision is disabled.
    let no_vision = resolve_child_tools(
        &["read_file".into(), "view_image".into()],
        &parent_defs,
        &[],
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        no_vision
            .iter()
            .map(ToolDefinition::name)
            .collect::<Vec<_>>(),
        vec!["read_file"]
    );

    // Built-in search suppresses competing Tavily web_search tool.
    let with_tavily = resolve_child_tools(
        &["web_search".into()],
        &[],
        std::slice::from_ref(&web_search),
        true,
        false,
    )
    .unwrap();
    assert_eq!(with_tavily.len(), 1);
    let suppressed =
        resolve_child_tools(&["web_search".into()], &[], &[web_search], true, true).unwrap();
    assert!(suppressed.is_empty());
}

#[test]
fn context_modes_preserve_fork_prefix_and_bound_summary_safely() {
    let parent_sys = "exact rendered parent prompt";
    let agent_sys = "independent agent prompt";
    assert_eq!(
        compose_child_system_prompts(AgentContextMode::Fork, parent_sys, agent_sys),
        vec![parent_sys, agent_sys]
    );
    assert_eq!(
        compose_child_system_prompts(AgentContextMode::Summary, parent_sys, agent_sys),
        vec![agent_sys]
    );
    assert_eq!(
        compose_child_system_prompts(AgentContextMode::Fresh, parent_sys, agent_sys),
        vec![agent_sys]
    );

    // Fork keeps parent messages verbatim before the delegated task.
    let parent_msgs = vec![VesicleMessage {
        role: MessageRole::User,
        content: "原始设定：".to_owned() + &"星辰".repeat(8_000),
        kind: None,
        reasoning_content: None,
        thinking_blocks: None,
        tool_call_id: None,
        tool_ok: None,
        tool_calls: Vec::new(),
        provider_state: None,
        web_search: None,
        images: None,
    }];

    let forked = context_messages(AgentContextMode::Fork, &parent_msgs, "Audit chapter 1");
    assert_eq!(forked.len(), 2);
    assert_eq!(forked[0].content, parent_msgs[0].content);
    assert_eq!(forked[1].content, "[delegated task]\nAudit chapter 1");

    // Summary bounds multibyte parent context to <= 12,000 chars without UTF-8 panics.
    let summarized = context_messages(AgentContextMode::Summary, &parent_msgs, "Audit chapter 1");
    assert_eq!(summarized.len(), 1);
    assert!(
        summarized[0]
            .content
            .starts_with("[bounded parent context]\n")
    );
    assert!(
        summarized[0]
            .content
            .ends_with("[delegated task]\nAudit chapter 1")
    );
    assert!(summarized[0].content.chars().count() < 12_100);

    let fresh = context_messages(AgentContextMode::Fresh, &parent_msgs, "Audit chapter 1");
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].content, "Audit chapter 1");
}

#[test]
fn bundled_research_profile_resolves_host_web_tools_and_error_normalization_covers_http_statuses() {
    let project = TempDir::new().unwrap();
    let user_cfg = TempDir::new().unwrap();
    let bundle = repo_root();
    let selection = load_selection(project.path(), user_cfg.path(), &bundle).unwrap();
    let assets = AssetStack::new(&selection, project.path(), user_cfg.path(), &bundle);

    let research = load_agent_profile("research", &assets).unwrap();
    let tools = resolve_child_tools(&research.tools, &[], &[], false, false).unwrap();
    let names: Vec<&str> = tools.iter().map(ToolDefinition::name).collect();
    assert!(names.contains(&"web_search"));
    assert!(names.contains(&"web_fetch"));
    assert!(!names.contains(&"view_image"));

    // Built-in search toggle suppresses web_search while keeping other web tools.
    let suppressed = resolve_child_tools(&research.tools, &[], &[], false, true).unwrap();
    assert!(!suppressed.iter().any(|t| t.name() == "web_search"));
    assert!(suppressed.iter().any(|t| t.name() == "web_fetch"));

    // HTTP status & prose error normalization.
    for msg in [
        "HTTP 401 unauthorized",
        "403 Forbidden",
        "request unauthorized",
    ] {
        assert_eq!(
            normalize_harness_adapter_error(msg).category,
            HarnessAdapterErrorCategory::Denied,
            "expected Denied for {msg}"
        );
    }
    for msg in [
        "HTTP 429 Too Many Requests",
        "gateway error 502",
        "service 503 unavailable",
        "upstream 504",
    ] {
        assert_eq!(
            normalize_harness_adapter_error(msg).category,
            HarnessAdapterErrorCategory::Transient,
            "expected Transient for {msg}"
        );
    }
}
