//! Real-Registry model tool surface and system-prompt composition.

use std::{collections::HashSet, path::Path};

use serde_json::Value;
use vesicle_agent_loop::{
    executor::filesystem_tool_definitions, interactions::interaction_tool_definitions,
    provider::ToolDefinition,
};
use vesicle_harness::{AssetStack, EngineProfile};
use vesicle_mcp::{McpRegistry, compose_mcp_output_persistence_hint};
use vesicle_permissions::PermissionRuntimeOptions;
use vesicle_process::{
    shell_profile::resolve_shell_profile,
    tools::{
        create_shell_exec_tool_definition, shell_output_tool_definition, shell_stop_tool_definition,
    },
};
use vesicle_providers::{
    ProviderAdapterConfig, ResolvedWebSearchSurface, WebSearchConfigView,
    resolve_web_search_surface,
};
use vesicle_session::SessionError;
use vesicle_skills::{
    ActivationRegistry, ResolveFilesystemSkillsOptions, ResolvedSkillCatalog,
    SessionCatalogRegistry, compose_skill_catalog_block, create_activate_skill_tool_definition,
    derive_session_activations, eligible_catalog_hashes, eligible_catalog_names,
    is_meaningful_skill_catalog_snapshot, parse_skill_catalog_snapshot,
    read_skill_resource_tool_definition, resolve_engine_eligible_catalog,
    run_skill_script_tool_definition, snapshot_skill_catalog,
};
use vesicle_subagents::agent_tool_definitions;

/// Complete, real-Registry-derived tool surface and system prompt components
/// for one turn or continuation.
pub struct ResolvedHostSurface {
    pub profile: EngineProfile,
    pub system_prompt: String,
    pub system_suffix: Vec<String>,
    pub tools: Vec<ToolDefinition>,
    pub skill_catalog: ResolvedSkillCatalog,
    pub skill_catalog_snapshot: Option<Value>,
    pub web_search_surface: ResolvedWebSearchSurface,
    pub mcp_tool_count: usize,
}

pub struct SurfaceInputs<'a> {
    pub project_root: &'a Path,
    pub user_config_dir: &'a Path,
    pub host_assets_dir: &'a Path,
    pub assets: &'a AssetStack<'a>,
    pub engine: &'a str,
    pub session_id: &'a str,
    pub snapshot: &'a Value,
    pub adapter_config: &'a ProviderAdapterConfig,
    pub permission: &'a PermissionRuntimeOptions,
    pub context_window: Option<f64>,
    pub tavily_configured: bool,
    pub skill_catalogs: &'a SessionCatalogRegistry,
    pub skill_activations: &'a ActivationRegistry,
    pub mcp_registry: Option<&'a McpRegistry>,
    pub mcp_output_persistence: bool,
}

/// Assemble the complete model-visible tool surface and prompt suffix from the
/// live Registries (`vesicle-harness`, `vesicle-tools`, `vesicle-process`,
/// `vesicle-skills`, `vesicle-mcp`, `vesicle-providers`, `vesicle-subagents`).
///
/// Stage strict invariant: zero model-visible tools, zero stopGates, zero MCP,
/// zero Skills, zero SubAgents, zero Tavily, zero process tools.
pub fn resolve_host_surface(
    inputs: &SurfaceInputs<'_>,
) -> Result<ResolvedHostSurface, SessionError> {
    let (mut profile, system_prompt, _) =
        crate::prompt::load_engine_prompt(inputs.assets, inputs.engine)
            .map_err(SessionError::from)?;

    let web_view = WebSearchConfigView::from(inputs.adapter_config);
    let web_search_surface = resolve_web_search_surface(
        &web_view,
        inputs.session_id,
        inputs.engine,
        &profile.default_tools,
        inputs.tavily_configured,
    );

    if inputs.engine == "stage" {
        if inputs.snapshot.is_null() {
            return Err(SessionError::new(
                "stage.bootstrap_required",
                "Stage sessions must start with /stage <character-card-path> <scenario-card-path> so bootstrap context is persisted before the first player action.",
            ));
        }
        let rendered_context = inputs.snapshot["stageBootstrap"]["renderedCharacterContext"]
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                SessionError::new(
                    "stage.missing_bootstrap",
                    "Stage session is missing frozen bootstrap metadata.",
                )
            })?;
        profile.stop_gates.clear();
        let system_suffix = vec![rendered_context.to_owned()];
        let empty_catalog = resolve_engine_eligible_catalog(
            &inputs.skill_catalogs.resolve_session_catalog(
                inputs.project_root,
                inputs.user_config_dir,
                "stage",
                inputs.session_id,
                None,
                inputs.context_window,
                &ResolveFilesystemSkillsOptions {
                    host_assets_directory: Some(inputs.host_assets_dir),
                    asset_stack: Some(inputs.assets),
                    harness_roots_override: None,
                },
            ),
            "stage",
        );
        return Ok(ResolvedHostSurface {
            profile,
            system_prompt,
            system_suffix,
            tools: Vec::new(),
            skill_catalog: empty_catalog,
            skill_catalog_snapshot: None,
            web_search_surface,
            mcp_tool_count: 0,
        });
    }

    let persisted_skills = inputs
        .snapshot
        .get("skillCatalogSnapshot")
        .and_then(parse_skill_catalog_snapshot);
    let fs_options = ResolveFilesystemSkillsOptions {
        host_assets_directory: Some(inputs.host_assets_dir),
        asset_stack: Some(inputs.assets),
        harness_roots_override: None,
    };
    let frozen_catalog = inputs.skill_catalogs.resolve_session_catalog(
        inputs.project_root,
        inputs.user_config_dir,
        inputs.engine,
        inputs.session_id,
        persisted_skills.as_ref(),
        inputs.context_window,
        &fs_options,
    );
    let eligible_catalog = resolve_engine_eligible_catalog(&frozen_catalog, inputs.engine);

    if let Some(records) = inputs.snapshot["records"].as_array() {
        let derived = derive_session_activations(records);
        inputs
            .skill_activations
            .hydrate(inputs.session_id, &derived);
        let eligible_hashes = eligible_catalog_hashes(&eligible_catalog);
        inputs
            .skill_activations
            .prune(inputs.session_id, &eligible_hashes);
    }

    let catalog_snapshot = snapshot_skill_catalog(&frozen_catalog);
    let skill_catalog_snapshot =
        is_meaningful_skill_catalog_snapshot(&catalog_snapshot).then(|| {
            serde_json::to_value(&catalog_snapshot).expect("serialize skill catalog snapshot")
        });

    let mut tools: Vec<ToolDefinition> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_unique = |tool: ToolDefinition| {
        if seen.insert(tool.name().to_owned()) {
            tools.push(tool);
        }
    };

    // 1. Guarded filesystem tools declared by the active Engine profile.
    for tool in filesystem_tool_definitions() {
        if profile.default_tools.iter().any(|name| name == tool.name())
            && (inputs.adapter_config.vision_enabled || tool.name() != "view_image")
        {
            push_unique(tool);
        }
    }

    // 2. Tavily web tools (mutually exclusive with built-in web search).
    for tool in &web_search_surface.tavily_tools {
        push_unique(tool.clone());
    }

    // 3. Interaction tools (gate only if Engine declares stopGates).
    for tool in interaction_tool_definitions() {
        if tool.name() == "request_confirmation" && profile.stop_gates.is_empty() {
            continue;
        }
        push_unique(tool);
    }

    // 4. Skill tools (host-owned, injected whenever the eligible catalog is non-empty).
    let skill_names = eligible_catalog_names(&eligible_catalog);
    if !skill_names.is_empty() {
        for raw in [
            create_activate_skill_tool_definition(&skill_names),
            read_skill_resource_tool_definition(),
            run_skill_script_tool_definition(),
        ] {
            let def: ToolDefinition = serde_json::from_value(raw).expect("valid Skill tool schema");
            push_unique(def);
        }
    }

    // 5. Process runtime tools when enabled by permissions or YOLO override.
    let shell_enabled =
        inputs.permission.shell_exec_enabled || inputs.permission.dangerously_skip_permissions;
    if shell_enabled {
        let preference = inputs
            .permission
            .shell_interpreter
            .parse()
            .map_err(|msg| SessionError::new("host.invalid_shell_interpreter", msg))?;
        let shell_profile = resolve_shell_profile(preference);
        if shell_profile.is_some() {
            let def: ToolDefinition =
                serde_json::from_value(create_shell_exec_tool_definition(shell_profile.as_ref()))
                    .expect("valid shell_exec tool schema");
            push_unique(def);
        }
        for raw in [shell_output_tool_definition(), shell_stop_tool_definition()] {
            let def: ToolDefinition = serde_json::from_value(raw).expect("valid shell tool schema");
            push_unique(def);
        }
    }

    // 6. Connected MCP server tools for this Engine.
    let mut mcp_tool_count = 0usize;
    if let Some(registry) = inputs.mcp_registry {
        for mcp_def in registry.definitions() {
            let value = serde_json::to_value(&mcp_def).expect("serialize MCP tool definition");
            let def: ToolDefinition =
                serde_json::from_value(value).expect("convert MCP tool definition");
            push_unique(def);
            mcp_tool_count += 1;
        }
    }

    // 7. SubAgent lifecycle tools (host-owned for all non-Stage engines).
    for tool in agent_tool_definitions() {
        push_unique(tool);
    }

    // Compose system-prompt suffix blocks from live Registries.
    let mut system_suffix = Vec::new();
    let skill_block = compose_skill_catalog_block(&eligible_catalog.catalog);
    if !skill_block.is_empty() {
        system_suffix.push(skill_block);
    }
    if inputs.mcp_output_persistence && mcp_tool_count > 0 {
        let mcp_hint = compose_mcp_output_persistence_hint(inputs.session_id);
        if !mcp_hint.is_empty() {
            system_suffix.push(mcp_hint);
        }
    }

    Ok(ResolvedHostSurface {
        profile,
        system_prompt,
        system_suffix,
        tools,
        skill_catalog: eligible_catalog,
        skill_catalog_snapshot,
        web_search_surface,
        mcp_tool_count,
    })
}
