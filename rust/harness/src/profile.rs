use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    FILE_LIMIT, Inventory, Layout, QualityMode, SourceState, bundled_root,
    overlays::{normalize, read_layer_file},
    verify_inventory,
};

use super::ledger::{LEDGER_PROTOCOL, verified_ledger};

pub(super) const ENGINES: [&str; 7] = [
    "etl",
    "runtime",
    "evaluate",
    "weaver",
    "weaver-orch",
    "dyad",
    "stage",
];
const CAPABILITIES: [&str; 10] = [
    "prism-harness/v1",
    "prism-driver/v1",
    "prism-host/vesicle@1",
    "prism-interaction/confirmation@1",
    "prism-interaction/select@1",
    "prism-agent/delegation@1",
    "quality-guard/anti-ai-flavor@1",
    "quality-detector/document-metrics@1",
    "quality-judge/anti-ai-flavor@1",
    "quality-policy/semantic-rewrite@1",
];
const HOST_TOOLS: &[&str] = &[
    "read_file",
    "write_file",
    "append_file",
    "copy_file",
    "create_directory",
    "create_file",
    "delete_directory",
    "delete_file",
    "grep_files",
    "list_directory",
    "move_directory",
    "move_file",
    "replace_in_file",
    "stat_path",
    "view_image",
    "web_crawl",
    "web_fetch",
    "web_map",
    "web_research",
    "web_search",
    "shell_exec",
    "shell_output",
    "shell_stop",
    "read_skill_resource",
    "run_skill_script",
];
const ADAPTER_TOOLS: &[&str] = &[
    "analyze_prose_quality",
    "ask_user_question",
    "interrupt_agent",
    "list_agents",
    "request_confirmation",
    "request_engine_switch",
    "send_message",
    "spawn_agent",
    "wait_agent",
];
const VALIDATORS: &[&str] = &[
    "character-card",
    "scenario-card",
    "runtime-packet",
    "evaluate-report",
];

pub struct EngineProfile {
    pub id: String,
    pub display_name: String,
    pub protocol_version: String,
    pub system_prompt: Vec<String>,
    pub default_tools: Vec<String>,
    pub validators: Vec<String>,
    pub stop_gates: Vec<String>,
    pub state_roots: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfile {
    pub id: String,
    pub display_name: String,
    pub description: String,
    pub system_prompt: Vec<String>,
    pub tools: Vec<String>,
    pub context_mode: String,
    pub model_policy: String,
    pub default_mode: String,
    pub max_turns: u64,
}

pub struct VerifiedPack {
    inventory: Inventory,
    engines: BTreeMap<String, EngineProfile>,
    agents: BTreeMap<String, AgentProfile>,
}

impl VerifiedPack {
    pub fn inventory(&self) -> &Inventory {
        &self.inventory
    }

    pub fn engines(&self) -> &BTreeMap<String, EngineProfile> {
        &self.engines
    }

    pub fn agents(&self) -> &BTreeMap<String, AgentProfile> {
        &self.agents
    }
}

pub fn verify_pack(root: &Path, layout: Layout) -> Result<VerifiedPack, &'static str> {
    let inventory = verify_inventory(root, layout)?;
    let manifest = inventory.manifest();
    if manifest.source_state != SourceState::Clean
        || manifest.driver.target_host != "Prism Vesicle"
        || manifest.driver.adapter_id != "vesicle-v1"
        || manifest.driver.adapter_version.split('.').next() != Some("1")
        || manifest
            .required_capabilities
            .iter()
            .any(|capability| !CAPABILITIES.contains(&capability.as_str()))
        || !manifest.quality_bindings.iter().all(|(owner, bindings)| {
            bindings
                .iter()
                .all(|(module, mode)| quality_allowed(owner, module, *mode, false))
        })
        || !manifest
            .agent_quality_bindings
            .iter()
            .all(|(owner, bindings)| {
                bindings
                    .iter()
                    .all(|(module, mode)| quality_allowed(owner, module, *mode, true))
            })
    {
        return Err("harness.incompatible_pack");
    }
    let external = external_assets(&inventory, root, layout)?;
    let (contract, adapter) = embedded(&inventory)?;
    let driver_agents = contract["agents"]
        .as_object()
        .ok_or("harness.invalid_driver")?;
    let driver_engines = contract["engines"]
        .as_object()
        .ok_or("harness.invalid_driver")?;
    let mut engines = BTreeMap::new();
    if !known_engines(manifest.profile_bindings.keys()) || !known_engines(driver_engines.keys()) {
        return Err("harness.invalid_engine_bindings");
    }
    for (id, path) in manifest.profile_bindings.iter() {
        if *path != format!("assets/engines/{id}.profile.yaml") {
            return Err("harness.invalid_engine_binding");
        }
        let profile =
            parse_engine_profile(inventory.asset(path).ok_or("harness.missing_profile")?, id)?;
        if manifest.prompt_bindings.get(id) != Some(&profile.system_prompt) {
            return Err("harness.invalid_engine_profile");
        }
        engines.insert(id.clone(), profile);
    }
    if driver_agents.len() != manifest.agent_profile_bindings.len() {
        return Err("harness.invalid_agent_bindings");
    }
    let mut agents = BTreeMap::new();
    for (id, path) in manifest.agent_profile_bindings.iter() {
        if !valid_agent_id(id) || *path != format!("assets/agents/{id}.agent.yaml") {
            return Err("harness.invalid_agent_binding");
        }
        let profile: AgentProfile = yaml_asset(&inventory, path)?;
        if profile.id != *id
            || manifest.agent_prompt_bindings.get(id) != Some(&profile.system_prompt)
            || profile.system_prompt.is_empty()
            || profile.system_prompt.iter().any(|path| {
                !(path.starts_with("assets/prompts/agents/")
                    || path.starts_with("assets/prompts/host/"))
            })
            || profile.tools.is_empty()
            || (profile.tools.len() != 1 || profile.tools[0] != "*")
                && profile.tools.iter().any(|tool| {
                    !HOST_TOOLS.contains(&tool.as_str())
                        || matches!(tool.as_str(), "shell_exec" | "shell_output" | "shell_stop")
                })
            || !matches!(profile.context_mode.as_str(), "fresh" | "summary" | "fork")
            || !matches!(profile.default_mode.as_str(), "foreground" | "background")
            || profile.model_policy != "inherit"
            || profile.max_turns == 0
            || driver_agents
                .get(id)
                .and_then(|agent| agent["defaultMode"].as_str())
                != Some(&profile.default_mode)
        {
            return Err("harness.invalid_agent_profile");
        }
        agents.insert(id.clone(), profile);
    }
    validate_operations(&inventory, driver_engines, driver_agents, &agents, &adapter)?;
    if engines
        .values()
        .any(|profile| profile.protocol_version == LEDGER_PROTOCOL)
    {
        verified_ledger(&inventory, &external, &engines, &agents)?;
    }
    Ok(VerifiedPack {
        inventory,
        engines,
        agents,
    })
}

fn yaml_asset<T: serde::de::DeserializeOwned>(
    inventory: &Inventory,
    path: &str,
) -> Result<T, &'static str> {
    let content = inventory.asset(path).ok_or("harness.missing_profile")?;
    let source = std::str::from_utf8(content).map_err(|_| "harness.invalid_profile")?;
    serde_saphyr::from_str(source).map_err(|_| "harness.invalid_profile")
}

fn external_assets(
    inventory: &Inventory,
    root: &Path,
    layout: Layout,
) -> Result<BTreeMap<String, Vec<u8>>, &'static str> {
    let mut assets = BTreeMap::new();
    if inventory.manifest().external_host_assets.is_empty() {
        return Ok(assets);
    }
    let host = if let Some(dir) =
        std::env::var_os("VESICLE_HOST_ASSETS_DIR").filter(|value| !value.is_empty())
    {
        std::path::PathBuf::from(dir)
    } else {
        let base = match layout {
            Layout::Bundled => root.to_owned(),
            Layout::Managed => bundled_root()?,
        };
        crate::host_assets_dir(&base)
    };
    let mut remaining = super::INVENTORY_LIMIT;
    for name in &inventory.manifest().external_host_assets {
        let relative = normalize(name, false)?;
        let bytes = read_layer_file(&host, &relative, remaining.min(FILE_LIMIT))?
            .ok_or("harness.external_asset_missing")?;
        remaining -= bytes.len();
        assets.insert(name.clone(), bytes);
    }
    Ok(assets)
}

fn quality_allowed(owner: &str, module: &str, mode: QualityMode, agent: bool) -> bool {
    use QualityMode::{Analyze, Observe, Off, Rewrite};
    mode == Off
        || module == "anti-ai-flavor"
            && match (agent, owner) {
                (false, "runtime") => matches!(mode, Observe | Rewrite),
                (false, "evaluate") | (true, "chapter-reviewer") => mode == Analyze,
                (false, "weaver" | "weaver-orch" | "dyad" | "stage") | (true, "scene-writer") => {
                    mode == Observe
                }
                _ => false,
            }
}

pub fn parse_engine_profile(content: &[u8], engine: &str) -> Result<EngineProfile, &'static str> {
    const INVALID: &str = "harness.invalid_engine_profile";
    let source = std::str::from_utf8(content).map_err(|_| INVALID)?;
    let mut scalars = BTreeMap::new();
    let mut lists = BTreeMap::<&str, Vec<String>>::new();
    let mut current = None::<&str>;
    for line in source.lines() {
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            let key = current.ok_or(INVALID)?;
            let item = text.strip_prefix("- ").ok_or(INVALID)?.trim();
            lists.get_mut(key).ok_or(INVALID)?.push(item.to_owned());
            continue;
        }
        let (key, value) = text.split_once(':').ok_or(INVALID)?;
        let key = key.trim();
        let value = value.trim();
        current = None;
        if value.is_empty() || value == "[]" {
            lists.insert(key, Vec::new());
            scalars.remove(key);
            if value.is_empty() {
                current = Some(key);
            }
        } else {
            scalars.insert(key, value);
            lists.remove(key);
        }
    }
    let scalar = |key| {
        scalars
            .get(key)
            .map(|value| (*value).to_owned())
            .ok_or(INVALID)
    };
    let mut list = |key| lists.remove(key).ok_or(INVALID);
    let profile = EngineProfile {
        id: scalar("id")?,
        display_name: scalar("displayName")?,
        protocol_version: scalar("protocolVersion")?,
        system_prompt: list("systemPrompt")?,
        default_tools: list("defaultTools")?,
        validators: list("validators")?,
        stop_gates: list("stopGates")?,
        state_roots: list("stateRoots")?,
    };
    if profile.id != engine
        || !ENGINES.contains(&engine)
        || profile.display_name.is_empty()
        || profile.protocol_version.is_empty()
        || profile.system_prompt.is_empty()
        || profile
            .system_prompt
            .iter()
            .any(|path| normalize(path, false).is_err())
        || engine != "stage"
            && profile.default_tools.iter().any(|tool| {
                !HOST_TOOLS.contains(&tool.as_str())
                    && !matches!(
                        tool.as_str(),
                        "activate_skill" | "config.load" | "prompt.load" | "session.write"
                    )
            })
        || profile
            .validators
            .iter()
            .any(|name| !VALIDATORS.contains(&name.as_str()))
    {
        return Err("harness.invalid_engine_profile");
    }
    Ok(profile)
}

fn json_asset(inventory: &Inventory, path: &str) -> Result<Value, &'static str> {
    let content = inventory
        .asset(path)
        .ok_or("harness.missing_embedded_manifest")?;
    let value: Value =
        serde_json::from_slice(content).map_err(|_| "harness.invalid_embedded_manifest")?;
    value
        .is_object()
        .then_some(value)
        .ok_or("harness.invalid_embedded_manifest")
}

fn embedded(inventory: &Inventory) -> Result<(Value, Value), &'static str> {
    let manifest = inventory.manifest();
    let capabilities: BTreeSet<&str> = manifest
        .required_capabilities
        .iter()
        .map(String::as_str)
        .collect();
    let contract = json_asset(inventory, &manifest.driver.contract)?;
    let adapter = json_asset(inventory, &manifest.driver.adapter)?;
    if contract["schema"] != "prism-driver-contract/v1"
        || nonempty(&contract["id"]).is_none()
        || nonempty(&contract["version"]).is_none()
        || adapter["schema"] != "prism-host-adapter/v1"
        || adapter["id"] != manifest.driver.adapter_id
        || adapter["version"] != manifest.driver.adapter_version
        || adapter["targetHost"] != manifest.driver.target_host
        || !declared(&adapter["capabilities"], &capabilities)
    {
        return Err("harness.invalid_driver");
    }
    for module in &manifest.rule_modules {
        let rule = json_asset(inventory, &module.manifest)?;
        if rule["schema"] != "rule-pack/v1"
            || rule["module"] != module.id
            || !declared(&rule["requiredCapabilities"], &capabilities)
        {
            return Err("harness.invalid_rule_module");
        }
        if module.id == "anti-ai-flavor" {
            super::quality::verify_quality(inventory, &module.manifest, &rule)?;
        }
    }
    Ok((contract, adapter))
}

fn validate_operations(
    inventory: &Inventory,
    engines: &serde_json::Map<String, Value>,
    driver_agents: &serde_json::Map<String, Value>,
    agents: &BTreeMap<String, AgentProfile>,
    adapter: &Value,
) -> Result<(), &'static str> {
    let capabilities: BTreeSet<&str> = inventory
        .manifest()
        .required_capabilities
        .iter()
        .map(String::as_str)
        .collect();
    let operations = adapter["operationBindings"]
        .as_object()
        .ok_or("harness.invalid_operation_bindings")?;
    let known_tool = |name: &str| HOST_TOOLS.contains(&name) || ADAPTER_TOOLS.contains(&name);
    for binding in operations.values() {
        let valid = match binding["kind"].as_str() {
            Some("tool-group") => strings(&binding["tools"])
                .is_some_and(|tools| !tools.is_empty() && tools.into_iter().all(known_tool)),
            Some("interaction-tool") => binding["tool"].as_str().is_some_and(known_tool),
            Some("optional-tool") => binding["tool"]
                .as_str()
                .is_some_and(|tool| !tool.is_empty()),
            Some("runtime-capability") => binding["capability"]
                .as_str()
                .is_some_and(|capability| capabilities.contains(capability)),
            _ => false,
        };
        if !valid {
            return Err("harness.invalid_operation_binding");
        }
    }
    if driver_agents
        .values()
        .any(|agent| strings(&agent["operations"]).is_none())
    {
        return Err("harness.invalid_driver_agent");
    }
    let interactions = adapter["interactionBindings"].as_object();
    if !adapter["interactionBindings"].is_null() && interactions.is_none()
        || interactions.is_some_and(|bindings| {
            bindings.values().any(|binding| {
                !binding.is_object()
                    || binding
                        .get("header")
                        .is_some_and(|header| nonempty(header).is_none())
            })
        })
    {
        return Err("harness.invalid_interaction_bindings");
    }
    let mut delegation_ids = BTreeSet::new();
    for (id, engine) in engines {
        let operations = strings(&engine["operations"]).ok_or("harness.invalid_driver_engine")?;
        let delegations = engine["delegations"]
            .as_array()
            .ok_or("harness.invalid_driver_delegation")?;
        let decisions = engine["interactions"]
            .as_array()
            .ok_or("harness.invalid_driver_interaction")?;
        let decision_id = format!("{id}.agent-failure");
        let has_retry_decision = validate_interactions(decisions, &decision_id)?;
        if !delegations.is_empty()
            && (!operations.contains("agent.delegate")
                || !has_retry_decision
                || nonempty(&adapter["interactionBindings"][&decision_id]["header"]).is_none())
        {
            return Err("harness.invalid_driver_delegation");
        }
        let mut used_agents = BTreeSet::new();
        for binding in delegations {
            let id = nonempty(&binding["id"]).ok_or("harness.invalid_driver_delegation")?;
            let agent = nonempty(&binding["agent"]).ok_or("harness.invalid_driver_delegation")?;
            if !delegation_ids.insert(id)
                || !used_agents.insert(agent)
                || nonempty(&binding["purpose"]).is_none()
                || binding["retryLimit"].as_u64().is_none_or(|limit| limit > 3)
                || agents
                    .get(agent)
                    .is_none_or(|profile| binding["mode"] != profile.default_mode)
            {
                return Err("harness.invalid_driver_delegation");
            }
        }
    }
    let has_delegations = !delegation_ids.is_empty();
    if has_delegations != capabilities.contains("prism-agent/delegation@1")
        || has_delegations
            && [
                ("agent.delegate", "spawn_agent"),
                ("interaction.select", "ask_user_question"),
            ]
            .iter()
            .any(|(operation, tool)| {
                !operations.get(*operation).is_some_and(|binding| {
                    binding["kind"] == "interaction-tool" && binding["tool"] == *tool
                })
            })
    {
        return Err("harness.invalid_driver_delegation");
    }
    Ok(())
}

fn validate_interactions(decisions: &[Value], retry_id: &str) -> Result<bool, &'static str> {
    const INVALID: &str = "harness.invalid_driver_interaction";
    let mut interaction_ids = BTreeSet::new();
    let mut has_retry = false;
    for decision in decisions {
        let id = nonempty(&decision["id"]).ok_or(INVALID)?;
        let operation = nonempty(&decision["operation"]).ok_or(INVALID)?;
        if !interaction_ids.insert(id) || nonempty(&decision["purpose"]).is_none() {
            return Err(INVALID);
        }
        let options = if decision["options"].is_null() {
            &[][..]
        } else {
            decision["options"].as_array().ok_or(INVALID)?.as_slice()
        };
        let mut option_ids = BTreeSet::new();
        for option in options {
            let id = nonempty(&option["id"]).ok_or(INVALID)?;
            if !option_ids.insert(id)
                || nonempty(&option["label"]).is_none()
                || nonempty(&option["description"]).is_none()
            {
                return Err(INVALID);
            }
        }
        if id == retry_id {
            has_retry = operation == "interaction.select"
                && (2..=4).contains(&options.len())
                && option_ids.contains("retry");
        }
    }
    Ok(has_retry)
}

pub(super) fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.is_empty())
}

pub(super) fn strings(value: &Value) -> Option<BTreeSet<&str>> {
    let list = value.as_array()?;
    let items: BTreeSet<_> = list.iter().map(nonempty).collect::<Option<_>>()?;
    (items.len() == list.len()).then_some(items)
}

fn declared(value: &Value, capabilities: &BTreeSet<&str>) -> bool {
    strings(value).is_some_and(|list| list.is_subset(capabilities))
}

fn known_engines<'a>(keys: impl Iterator<Item = &'a String>) -> bool {
    let actual: BTreeSet<_> = keys.map(String::as_str).collect();
    actual == ENGINES.into_iter().collect()
}

fn valid_agent_id(id: &str) -> bool {
    id.len() <= 64
        && id
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_lowercase())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
