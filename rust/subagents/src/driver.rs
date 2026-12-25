use std::{
    collections::{BTreeMap, HashSet},
    fmt,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use vesicle_harness::{PackIdentity, Selection};

use crate::types::{AgentDelegationMetadata, AgentExecutionMode};

pub const BUNDLED_HOST_AGENT_IDS: [&str; 5] =
    ["explore", "general", "plan", "research", "reviewer"];

const MAX_HARNESS_DELEGATION_RETRIES: u32 = 3;

pub fn is_bundled_host_agent_id(value: &str) -> bool {
    BUNDLED_HOST_AGENT_IDS.contains(&value)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessAdapterErrorCategory {
    Unsupported,
    InvalidRequest,
    Denied,
    NotFound,
    Conflict,
    Transient,
    Failed,
}

impl HarnessAdapterErrorCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::InvalidRequest => "invalid_request",
            Self::Denied => "denied",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Transient => "transient",
            Self::Failed => "failed",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HarnessAdapterError {
    pub category: HarnessAdapterErrorCategory,
    pub message: String,
}

impl HarnessAdapterError {
    pub fn new(category: HarnessAdapterErrorCategory, message: impl Into<String>) -> Self {
        Self {
            category,
            message: message.into(),
        }
    }
}

impl fmt::Display for HarnessAdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HarnessAdapterError {}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDelegation {
    pub id: String,
    pub agent: String,
    pub mode: AgentExecutionMode,
    pub purpose: String,
    pub retry_limit: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInteractionOption {
    pub id: String,
    pub label: String,
    pub description: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInteraction {
    pub id: String,
    pub operation: String,
    pub purpose: String,
    pub options: Vec<HarnessInteractionOption>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDriverEngine {
    pub operations: Vec<String>,
    pub interactions: Vec<HarnessInteraction>,
    pub delegations: Vec<HarnessDelegation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDriverAgent {
    pub operations: Vec<String>,
    pub default_mode: AgentExecutionMode,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDriverContract {
    pub schema: String,
    pub id: String,
    pub version: String,
    pub engines: BTreeMap<String, HarnessDriverEngine>,
    pub agents: BTreeMap<String, HarnessDriverAgent>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessInteractionBinding {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessHostAdapter {
    pub schema: String,
    pub id: String,
    pub version: String,
    pub target_host: String,
    pub operation_bindings: BTreeMap<String, Map<String, Value>>,
    pub interaction_bindings: BTreeMap<String, HarnessInteractionBinding>,
}

#[derive(Clone, Debug)]
pub struct HarnessRuntimeContext {
    pub pack_id: String,
    pub pack_version: String,
    pub source_commit: String,
    pub manifest_sha256: String,
    pub driver: HarnessDriverContract,
    pub adapter: HarnessHostAdapter,
    pub identity: Option<PackIdentity>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundHarnessDelegation {
    pub id: String,
    pub agent: String,
    pub mode: AgentExecutionMode,
    pub purpose: String,
    pub retry_limit: u32,
    pub parent_engine: String,
    pub pack_id: String,
    pub pack_version: String,
    pub driver_id: String,
    pub driver_version: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuestionOption {
    pub id: String,
    pub label: String,
    pub description: String,
    pub kind: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UserQuestionRequest {
    pub header: String,
    pub question: String,
    pub options: Vec<UserQuestionOption>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDelegationFailureInteraction {
    pub interaction_id: String,
    pub question: UserQuestionRequest,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDelegationFailedRun {
    pub run_id: String,
    pub handle: String,
    pub delegation: AgentDelegationMetadata,
    pub error_category: HarnessAdapterErrorCategory,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessDelegationDecision {
    pub interaction_id: String,
    pub question: UserQuestionRequest,
    pub failed: HarnessDelegationFailedRun,
}

/// Load the verified Harness Driver contract and host adapter from an active selection.
pub fn load_harness_runtime_context(
    selection: &Selection,
) -> Result<HarnessRuntimeContext, String> {
    let inventory = selection.pack.inventory();
    let contract_bytes = inventory
        .asset("assets/prism-driver/contract.json")
        .ok_or_else(|| "Missing assets/prism-driver/contract.json in Harness pack.".to_owned())?;
    let adapter_bytes = inventory
        .asset("assets/prism-driver/adapter.json")
        .ok_or_else(|| "Missing assets/prism-driver/adapter.json in Harness pack.".to_owned())?;
    let contract_json: Value = serde_json::from_slice(contract_bytes)
        .map_err(|error| format!("Invalid Harness Driver Contract JSON: {error}"))?;
    let adapter_json: Value = serde_json::from_slice(adapter_bytes)
        .map_err(|error| format!("Invalid Harness Host Adapter JSON: {error}"))?;
    let driver = parse_harness_driver_contract(&contract_json)?;
    let adapter = parse_harness_host_adapter(&adapter_json)?;
    let engine_ids: Vec<String> = selection.pack.engines().keys().cloned().collect();
    let agent_ids: Vec<String> = selection.pack.agents().keys().cloned().collect();
    validate_harness_delegation_contract(&driver, &adapter, &engine_ids, &agent_ids)?;

    Ok(HarnessRuntimeContext {
        pack_id: selection.identity.pack_id.clone(),
        pack_version: selection.identity.pack_version.clone(),
        source_commit: selection.identity.source_commit.clone(),
        manifest_sha256: selection.identity.manifest_sha256.clone(),
        driver,
        adapter,
        identity: Some(selection.identity.clone()),
    })
}

pub fn parse_harness_driver_contract(value: &Value) -> Result<HarnessDriverContract, String> {
    let raw = read_object(value, "Harness Driver Contract")?;
    let schema = read_string(raw.get("schema"), "Harness Driver Contract schema")?;
    if schema != "prism-driver-contract/v1" {
        return Err(format!(
            "Unsupported Harness Driver Contract schema \"{schema}\"."
        ));
    }
    let agents_raw = read_object(
        raw.get("agents").unwrap_or(&Value::Null),
        "Harness Driver Contract agents",
    )?;
    let engines_raw = read_object(
        raw.get("engines").unwrap_or(&Value::Null),
        "Harness Driver Contract engines",
    )?;

    let mut agents = BTreeMap::new();
    for (id, entry) in agents_raw {
        assert_agent_id(id)?;
        let agent = read_object(entry, &format!("Harness Driver Agent {id}"))?;
        agents.insert(
            id.clone(),
            HarnessDriverAgent {
                operations: read_string_list(
                    agent.get("operations"),
                    &format!("Harness Driver Agent {id} operations"),
                )?,
                default_mode: read_mode(
                    agent.get("defaultMode"),
                    &format!("Harness Driver Agent {id} defaultMode"),
                )?,
            },
        );
    }

    let mut delegation_ids = HashSet::new();
    let mut engines = BTreeMap::new();
    for (id, entry) in engines_raw {
        let engine = read_object(entry, &format!("Harness Driver Engine {id}"))?;
        let mut delegations = Vec::new();
        for (index, item) in read_list(
            engine.get("delegations"),
            &format!("Harness Driver Engine {id} delegations"),
        )?
        .iter()
        .enumerate()
        {
            let delegation = read_object(
                item,
                &format!("Harness Driver Engine {id} delegation {}", index + 1),
            )?;
            let parsed = HarnessDelegation {
                id: read_string(
                    delegation.get("id"),
                    &format!("Harness Driver Engine {id} delegation id"),
                )?,
                agent: read_string(
                    delegation.get("agent"),
                    &format!("Harness Driver Engine {id} delegation agent"),
                )?,
                mode: read_mode(
                    delegation.get("mode"),
                    &format!("Harness Driver Engine {id} delegation mode"),
                )?,
                purpose: read_string(
                    delegation.get("purpose"),
                    &format!("Harness Driver Engine {id} delegation purpose"),
                )?,
                retry_limit: read_retry_limit(
                    delegation.get("retryLimit"),
                    &format!("Harness Driver Engine {id} delegation retryLimit"),
                )?,
            };
            if !delegation_ids.insert(parsed.id.clone()) {
                return Err(format!(
                    "Harness Driver Contract contains duplicate delegation id \"{}\".",
                    parsed.id
                ));
            }
            delegations.push(parsed);
        }

        let mut interaction_ids = HashSet::new();
        let mut interactions = Vec::new();
        for (index, item) in read_list(
            engine.get("interactions"),
            &format!("Harness Driver Engine {id} interactions"),
        )?
        .iter()
        .enumerate()
        {
            let interaction = read_object(
                item,
                &format!("Harness Driver Engine {id} interaction {}", index + 1),
            )?;
            let interaction_id = read_string(
                interaction.get("id"),
                &format!("Harness Driver Engine {id} interaction id"),
            )?;
            if !interaction_ids.insert(interaction_id.clone()) {
                return Err(format!(
                    "Harness Driver Engine {id} contains duplicate interaction id \"{interaction_id}\"."
                ));
            }
            let raw_options = match interaction.get("options") {
                None | Some(Value::Null) => &[][..],
                Some(value) => read_list(
                    Some(value),
                    &format!("Harness Driver Engine {id} interaction options"),
                )?
                .as_slice(),
            };
            let mut option_ids = HashSet::new();
            let mut options = Vec::with_capacity(raw_options.len());
            for (opt_idx, option) in raw_options.iter().enumerate() {
                let parsed = read_object(
                    option,
                    &format!(
                        "Harness Driver Engine {id} interaction option {}",
                        opt_idx + 1
                    ),
                )?;
                let opt_id = read_string(
                    parsed.get("id"),
                    &format!("Harness Driver Engine {id} interaction option id"),
                )?;
                if !option_ids.insert(opt_id.clone()) {
                    return Err(format!(
                        "Harness Driver Engine {id} interaction {interaction_id} contains duplicate option ids."
                    ));
                }
                options.push(HarnessInteractionOption {
                    id: opt_id,
                    label: read_string(
                        parsed.get("label"),
                        &format!("Harness Driver Engine {id} interaction option label"),
                    )?,
                    description: read_string(
                        parsed.get("description"),
                        &format!("Harness Driver Engine {id} interaction option description"),
                    )?,
                });
            }
            interactions.push(HarnessInteraction {
                id: interaction_id,
                operation: read_string(
                    interaction.get("operation"),
                    &format!("Harness Driver Engine {id} interaction operation"),
                )?,
                purpose: read_string(
                    interaction.get("purpose"),
                    &format!("Harness Driver Engine {id} interaction purpose"),
                )?,
                options,
            });
        }

        engines.insert(
            id.clone(),
            HarnessDriverEngine {
                operations: read_string_list(
                    engine.get("operations"),
                    &format!("Harness Driver Engine {id} operations"),
                )?,
                delegations,
                interactions,
            },
        );
    }

    Ok(HarnessDriverContract {
        schema,
        id: read_string(raw.get("id"), "Harness Driver Contract id")?,
        version: read_string(raw.get("version"), "Harness Driver Contract version")?,
        engines,
        agents,
    })
}

pub fn parse_harness_host_adapter(value: &Value) -> Result<HarnessHostAdapter, String> {
    let raw = read_object(value, "Harness Host Adapter")?;
    let schema = read_string(raw.get("schema"), "Harness Host Adapter schema")?;
    if schema != "prism-host-adapter/v1" {
        return Err(format!(
            "Unsupported Harness Host Adapter schema \"{schema}\"."
        ));
    }
    let op_raw = read_object(
        raw.get("operationBindings").unwrap_or(&Value::Null),
        "Harness Host Adapter operationBindings",
    )?;
    let mut operation_bindings = BTreeMap::new();
    for (op, binding) in op_raw {
        operation_bindings.insert(
            op.clone(),
            read_object(
                binding,
                &format!("Harness Host Adapter operation binding {op}"),
            )?
            .clone(),
        );
    }

    let empty = Value::Object(Map::new());
    let inter_val = match raw.get("interactionBindings") {
        None | Some(Value::Null) => &empty,
        Some(v) => v,
    };
    let inter_raw = read_object(inter_val, "Harness Host Adapter interactionBindings")?;
    let mut interaction_bindings = BTreeMap::new();
    for (id, value) in inter_raw {
        let binding = read_object(
            value,
            &format!("Harness Host Adapter interaction binding {id}"),
        )?;
        let header = match binding.get("header") {
            None | Some(Value::Null) => None,
            Some(v) => Some(read_string(
                Some(v),
                &format!("Harness Host Adapter interaction binding {id} header"),
            )?),
        };
        interaction_bindings.insert(id.clone(), HarnessInteractionBinding { header });
    }

    Ok(HarnessHostAdapter {
        schema,
        id: read_string(raw.get("id"), "Harness Host Adapter id")?,
        version: read_string(raw.get("version"), "Harness Host Adapter version")?,
        target_host: read_string(raw.get("targetHost"), "Harness Host Adapter targetHost")?,
        operation_bindings,
        interaction_bindings,
    })
}

pub fn validate_harness_delegation_contract(
    contract: &HarnessDriverContract,
    adapter: &HarnessHostAdapter,
    engine_ids: &[String],
    agent_ids: &[String],
) -> Result<(), String> {
    let known_engines: HashSet<&str> = engine_ids.iter().map(String::as_str).collect();
    let known_agents: HashSet<&str> = agent_ids.iter().map(String::as_str).collect();
    let mut contract_agents: Vec<&str> = contract.agents.keys().map(String::as_str).collect();
    contract_agents.sort_unstable();
    let mut sorted_known: Vec<&str> = known_agents.iter().copied().collect();
    sorted_known.sort_unstable();
    if contract_agents != sorted_known {
        return Err(
            "Harness Driver Contract Agent inventory does not match Harness Agent profile bindings."
                .into(),
        );
    }

    let mut has_delegations = false;
    for (engine_id, engine) in &contract.engines {
        if !known_engines.contains(engine_id.as_str()) {
            return Err(format!(
                "Harness Driver Contract references unknown Engine \"{engine_id}\"."
            ));
        }
        if engine.delegations.is_empty() {
            continue;
        }
        has_delegations = true;
        if !engine.operations.iter().any(|op| op == "agent.delegate") {
            return Err(format!(
                "Harness Driver Engine {engine_id} declares delegations without agent.delegate."
            ));
        }
        let mut seen_agents = HashSet::new();
        for delegation in &engine.delegations {
            if !known_agents.contains(delegation.agent.as_str()) {
                return Err(format!(
                    "Harness delegation {} references unknown Agent \"{}\".",
                    delegation.id, delegation.agent
                ));
            }
            if !seen_agents.insert(delegation.agent.as_str()) {
                return Err(format!(
                    "Harness Driver Engine {engine_id} has ambiguous delegations for Agent \"{}\".",
                    delegation.agent
                ));
            }
            if contract
                .agents
                .get(&delegation.agent)
                .map(|agent| agent.default_mode)
                != Some(delegation.mode)
            {
                return Err(format!(
                    "Harness delegation {} mode does not match Agent {} defaultMode.",
                    delegation.id, delegation.agent
                ));
            }
        }
        let decision_id = format!("{engine_id}.agent-failure");
        let decision = engine
            .interactions
            .iter()
            .find(|interaction| interaction.id == decision_id);
        let Some(decision) = decision else {
            return Err(format!(
                "Harness Driver Engine {engine_id} must declare the {decision_id} user decision point."
            ));
        };
        if decision.operation != "interaction.select" || !(2..=4).contains(&decision.options.len())
        {
            return Err(format!(
                "Harness Driver Engine {engine_id} must declare the {decision_id} user decision point."
            ));
        }
        if !decision.options.iter().any(|option| option.id == "retry") {
            return Err(format!(
                "Harness Driver Engine {engine_id} failure decision must declare the retry option."
            ));
        }
        if adapter
            .interaction_bindings
            .get(&decision_id)
            .and_then(|binding| binding.header.as_deref())
            .is_none()
        {
            return Err(format!(
                "Harness Host Adapter must bind a header for {decision_id}."
            ));
        }
    }

    if has_delegations {
        let delegate = adapter.operation_bindings.get("agent.delegate");
        let valid_delegate = delegate.is_some_and(|binding| {
            binding.get("kind").and_then(Value::as_str) == Some("interaction-tool")
                && binding.get("tool").and_then(Value::as_str) == Some("spawn_agent")
        });
        if !valid_delegate {
            return Err("Harness Host Adapter agent.delegate must bind to spawn_agent.".into());
        }
        let select = adapter.operation_bindings.get("interaction.select");
        let valid_select = select.is_some_and(|binding| {
            binding.get("kind").and_then(Value::as_str) == Some("interaction-tool")
                && binding.get("tool").and_then(Value::as_str) == Some("ask_user_question")
        });
        if !valid_select {
            return Err(
                "Harness Host Adapter interaction.select must bind to ask_user_question.".into(),
            );
        }
    }
    Ok(())
}

pub fn bind_harness_delegation(
    runtime: &HarnessRuntimeContext,
    parent_engine: &str,
    requested_agent: &str,
    requested_mode: Option<AgentExecutionMode>,
) -> Result<BoundHarnessDelegation, HarnessAdapterError> {
    let Some(engine) = runtime.driver.engines.get(parent_engine) else {
        return Err(HarnessAdapterError::new(
            HarnessAdapterErrorCategory::Unsupported,
            format!("Harness Driver does not declare Engine \"{parent_engine}\"."),
        ));
    };
    let matches: Vec<&HarnessDelegation> = engine
        .delegations
        .iter()
        .filter(|delegation| delegation.agent == requested_agent)
        .collect();
    if matches.is_empty() {
        return Err(HarnessAdapterError::new(
            HarnessAdapterErrorCategory::InvalidRequest,
            format!(
                "Engine \"{parent_engine}\" does not declare delegation to Agent \"{requested_agent}\"."
            ),
        ));
    }
    if matches.len() > 1 {
        return Err(HarnessAdapterError::new(
            HarnessAdapterErrorCategory::Conflict,
            format!(
                "Engine \"{parent_engine}\" has ambiguous delegations to Agent \"{requested_agent}\"."
            ),
        ));
    }
    let delegation = matches[0];
    if let Some(mode) = requested_mode
        && mode != delegation.mode
    {
        return Err(HarnessAdapterError::new(
            HarnessAdapterErrorCategory::InvalidRequest,
            format!(
                "Delegation {} fixes mode to {}; requested {} is not allowed.",
                delegation.id,
                delegation.mode.as_str(),
                mode.as_str()
            ),
        ));
    }
    Ok(BoundHarnessDelegation {
        id: delegation.id.clone(),
        agent: delegation.agent.clone(),
        mode: delegation.mode,
        purpose: delegation.purpose.clone(),
        retry_limit: delegation.retry_limit,
        parent_engine: parent_engine.to_owned(),
        pack_id: runtime.pack_id.clone(),
        pack_version: runtime.pack_version.clone(),
        driver_id: runtime.driver.id.clone(),
        driver_version: runtime.driver.version.clone(),
    })
}

pub fn harness_delegation_failure_interaction(
    runtime: &HarnessRuntimeContext,
    parent_engine: &str,
) -> Result<HarnessDelegationFailureInteraction, HarnessAdapterError> {
    let interaction_id = format!("{parent_engine}.agent-failure");
    let interaction = runtime
        .driver
        .engines
        .get(parent_engine)
        .and_then(|engine| {
            engine
                .interactions
                .iter()
                .find(|candidate| candidate.id == interaction_id)
        });
    let Some(interaction) =
        interaction.filter(|candidate| candidate.operation == "interaction.select")
    else {
        return Err(HarnessAdapterError::new(
            HarnessAdapterErrorCategory::Unsupported,
            format!("Harness Driver does not declare {interaction_id}."),
        ));
    };
    let header = runtime
        .adapter
        .interaction_bindings
        .get(&interaction_id)
        .and_then(|binding| binding.header.clone())
        .unwrap_or_else(|| "SubAgent failure".to_owned());
    Ok(HarnessDelegationFailureInteraction {
        interaction_id,
        question: UserQuestionRequest {
            header,
            question: interaction.purpose.clone(),
            options: interaction
                .options
                .iter()
                .map(|option| UserQuestionOption {
                    id: option.id.clone(),
                    label: option.label.clone(),
                    description: option.description.clone(),
                    kind: "model".to_owned(),
                })
                .collect(),
        },
    })
}

pub fn harness_delegation_failure_decision(
    runtime: &HarnessRuntimeContext,
    parent_engine: &str,
    failed: HarnessDelegationFailedRun,
) -> Result<HarnessDelegationDecision, HarnessAdapterError> {
    let interaction = harness_delegation_failure_interaction(runtime, parent_engine)?;
    Ok(HarnessDelegationDecision {
        interaction_id: interaction.interaction_id,
        question: interaction.question,
        failed,
    })
}

/// Normalize an untyped error message into a Harness adapter error category.
pub fn normalize_harness_adapter_error(message: &str) -> HarnessAdapterError {
    let lower = message.to_ascii_lowercase();
    let category = if lower.contains("permission denied")
        || lower.contains("permission rejected")
        || has_word(&lower, "denied")
        || has_word(&lower, "unauthorized")
        || has_word(&lower, "forbidden")
        || has_word(&lower, "401")
        || has_word(&lower, "403")
    {
        HarnessAdapterErrorCategory::Denied
    } else if lower.contains("not found")
        || lower.contains("missing")
        || lower.contains("cannot access")
        || lower.contains("enoent")
        || has_word(&lower, "404")
    {
        HarnessAdapterErrorCategory::NotFound
    } else if lower.contains("conflict")
        || lower.contains("already owned")
        || lower.contains("overlapping path")
        || has_word(&lower, "409")
    {
        HarnessAdapterErrorCategory::Conflict
    } else if lower.contains("timeout")
        || lower.contains("timed out")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("network")
        || lower.contains("temporar")
        || lower.contains("unavailable")
        || has_word(&lower, "429")
        || has_word(&lower, "502")
        || has_word(&lower, "503")
        || has_word(&lower, "504")
    {
        HarnessAdapterErrorCategory::Transient
    } else if lower.contains("unsupported") || lower.contains("not implemented") {
        HarnessAdapterErrorCategory::Unsupported
    } else if lower.contains("invalid")
        || lower.contains("malformed")
        || lower.contains("must ")
        || lower.contains("unknown agent")
        || lower.contains("not declare")
    {
        HarnessAdapterErrorCategory::InvalidRequest
    } else {
        HarnessAdapterErrorCategory::Failed
    };
    HarnessAdapterError::new(category, message)
}

fn has_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
        .any(|token| token == word)
}

fn read_object<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| format!("{label} must be an object."))
}

fn read_list<'a>(value: Option<&'a Value>, label: &str) -> Result<&'a Vec<Value>, String> {
    value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label} must be a list."))
}

fn read_string(value: Option<&Value>, label: &str) -> Result<String, String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{label} must be a non-empty string."))
}

fn read_string_list(value: Option<&Value>, label: &str) -> Result<Vec<String>, String> {
    let items = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{label} must be a list of non-empty strings."))?;
    let mut result = Vec::with_capacity(items.len());
    let mut seen = HashSet::new();
    for item in items {
        let Some(text) = item.as_str().filter(|s| !s.is_empty()) else {
            return Err(format!("{label} must be a list of non-empty strings."));
        };
        if !seen.insert(text) {
            return Err(format!("{label} must contain unique values."));
        }
        result.push(text.to_owned());
    }
    Ok(result)
}

fn read_mode(value: Option<&Value>, label: &str) -> Result<AgentExecutionMode, String> {
    match value.and_then(Value::as_str) {
        Some("foreground") => Ok(AgentExecutionMode::Foreground),
        Some("background") => Ok(AgentExecutionMode::Background),
        _ => Err(format!("{label} must be foreground or background.")),
    }
}

fn read_retry_limit(value: Option<&Value>, label: &str) -> Result<u32, String> {
    let number = value
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{label} must be a non-negative integer."))?;
    if number > u64::from(MAX_HARNESS_DELEGATION_RETRIES) {
        return Err(format!(
            "{label} exceeds the host maximum of {MAX_HARNESS_DELEGATION_RETRIES}."
        ));
    }
    Ok(number as u32)
}

pub(crate) fn assert_agent_id(id: &str) -> Result<(), String> {
    let mut chars = id.chars();
    let valid = id.len() <= 64
        && chars.next().is_some_and(|ch| ch.is_ascii_lowercase())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if !valid {
        return Err(format!(
            "Invalid agent profile id \"{id}\". Use lowercase letters, digits, and hyphens."
        ));
    }
    Ok(())
}
