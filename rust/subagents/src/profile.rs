use std::collections::HashMap;

use vesicle_harness::AssetStack;

use crate::{
    driver::assert_agent_id,
    types::{
        AgentContextMode, AgentExecutionMode, AgentModelPolicy, AgentProfile, AgentProfileAsset,
    },
};

/// List all valid installed Agent Profiles from the active asset overlay stack
/// (project > user > managed/bundled Harness > host extensions).
pub fn list_agent_profiles(assets: &AssetStack<'_>) -> Result<Vec<AgentProfile>, String> {
    let children = match assets.directory_children("assets/agents") {
        Ok(children) => children,
        Err("harness.asset_missing") => return Ok(Vec::new()),
        Err(code) => return Err(format!("Cannot list assets/agents: {code}")),
    };
    let mut profiles = Vec::new();
    for (name, info) in children {
        if info.is_dir() {
            continue;
        }
        let Some(id) = name.strip_suffix(".agent.yaml") else {
            continue;
        };
        profiles.push(load_agent_profile(id, assets)?);
    }
    Ok(profiles)
}

/// Load and validate one Agent Profile by id through the active asset overlay stack.
pub fn load_agent_profile(id: &str, assets: &AssetStack<'_>) -> Result<AgentProfile, String> {
    assert_agent_id(id)?;
    let logical_path = format!("assets/agents/{id}.agent.yaml");
    let asset = assets.read(&logical_path).map_err(|code| match code {
        "harness.asset_missing" => format!("Prism asset not found: {logical_path}."),
        other => format!("Cannot load agent profile {logical_path}: {other}."),
    })?;
    let source = std::str::from_utf8(&asset.content)
        .map_err(|_| format!("Agent profile {logical_path} is not valid UTF-8."))?;
    let raw = parse_flat_profile(source)?;

    let declared_id = read_string(&raw, "id")?;
    if declared_id != id {
        return Err(format!(
            "Agent profile mismatch: file {logical_path} declares id \"{declared_id}\" but was loaded as \"{id}\"."
        ));
    }
    assert_agent_id(&declared_id)?;

    let system_prompt = read_string_list(&raw, "systemPrompt")?;
    if system_prompt.is_empty() {
        return Err(format!(
            "Agent profile \"{id}\" must declare at least one systemPrompt path."
        ));
    }
    for path in &system_prompt {
        if !path.starts_with("assets/prompts/agents/") && !path.starts_with("assets/prompts/host/")
        {
            return Err(format!(
                "Agent profile \"{id}\" systemPrompt paths must stay under assets/prompts/agents/ or assets/prompts/host/: {path}."
            ));
        }
        assets.read(path).map_err(|code| match code {
            "harness.asset_missing" => format!("Prism asset not found: {path}."),
            other => format!("Cannot access prompt asset {path}: {other}."),
        })?;
    }

    let tools = read_string_list(&raw, "tools")?;
    if tools.is_empty() {
        return Err(format!(
            "Agent profile \"{id}\" must declare at least one tool or \"*\"."
        ));
    }
    if tools.iter().any(|tool| tool == "*") && tools.len() != 1 {
        return Err(format!(
            "Agent profile \"{id}\" must use \"*\" alone instead of mixing it with named tools."
        ));
    }

    let context_mode = match read_string(&raw, "contextMode")?.as_str() {
        "fresh" => AgentContextMode::Fresh,
        "summary" => AgentContextMode::Summary,
        "fork" => AgentContextMode::Fork,
        _ => {
            return Err(
                "Agent profile field \"contextMode\" must be one of: fresh, summary, fork.".into(),
            );
        }
    };
    let model_policy = match read_string(&raw, "modelPolicy")?.as_str() {
        "inherit" => AgentModelPolicy::Inherit,
        _ => return Err("Agent profile field \"modelPolicy\" must be one of: inherit.".into()),
    };
    let default_mode = match read_string(&raw, "defaultMode")?.as_str() {
        "foreground" => AgentExecutionMode::Foreground,
        "background" => AgentExecutionMode::Background,
        _ => {
            return Err(
                "Agent profile field \"defaultMode\" must be one of: foreground, background."
                    .into(),
            );
        }
    };
    let max_turns = read_positive_integer(&raw, "maxTurns")?;

    Ok(AgentProfile {
        id: id.to_owned(),
        display_name: read_string(&raw, "displayName")?,
        description: read_string(&raw, "description")?,
        system_prompt,
        tools,
        context_mode,
        model_policy,
        default_mode,
        max_turns,
        asset: AgentProfileAsset {
            path: logical_path,
            source: asset.source.label().to_owned(),
        },
    })
}

/// Load and concatenate all prompt assets declared by an Agent Profile.
pub fn load_agent_system_prompt(
    profile: &AgentProfile,
    assets: &AssetStack<'_>,
) -> Result<String, String> {
    let mut parts = Vec::with_capacity(profile.system_prompt.len());
    for path in &profile.system_prompt {
        let asset = assets.read(path).map_err(|code| match code {
            "harness.asset_missing" => format!("Prism asset not found: {path}."),
            other => format!("Cannot read agent prompt {path}: {other}."),
        })?;
        let text = std::str::from_utf8(&asset.content)
            .map_err(|_| format!("Agent prompt {path} is not valid UTF-8."))?;
        parts.push(text.trim().to_owned());
    }
    Ok(parts.join("\n\n"))
}

enum ProfileValue {
    Scalar(String),
    List(Vec<String>),
}

fn parse_flat_profile(source: &str) -> Result<HashMap<String, ProfileValue>, String> {
    let mut map: HashMap<String, ProfileValue> = HashMap::new();
    let mut list_key: Option<String> = None;
    for (index, raw_line) in source.split('\n').enumerate() {
        let line = raw_line.trim_end_matches('\r').trim_end();
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(|ch: char| ch.is_whitespace()) {
            let Some(item) = trimmed.strip_prefix("- ") else {
                return Err(format!(
                    "Agent profile parse error on line {}: unexpected indentation.",
                    index + 1
                ));
            };
            let Some(ref key) = list_key else {
                return Err(format!(
                    "Agent profile parse error on line {}: unexpected indentation.",
                    index + 1
                ));
            };
            let entry = map
                .entry(key.clone())
                .or_insert_with(|| ProfileValue::List(Vec::new()));
            if let ProfileValue::List(items) = entry {
                items.push(unquote(item.trim()));
            }
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            return Err(format!(
                "Agent profile parse error on line {}: missing key colon.",
                index + 1
            ));
        };
        let key = raw_key.trim();
        if key.is_empty() {
            return Err(format!(
                "Agent profile parse error on line {}: missing key colon.",
                index + 1
            ));
        }
        if map.contains_key(key) {
            return Err(format!(
                "Agent profile parse error on line {}: duplicate field \"{key}\".",
                index + 1
            ));
        }
        let value = raw_val.trim();
        if value.is_empty() {
            list_key = Some(key.to_owned());
            map.insert(key.to_owned(), ProfileValue::List(Vec::new()));
        } else if value == "[]" {
            list_key = None;
            map.insert(key.to_owned(), ProfileValue::List(Vec::new()));
        } else {
            list_key = None;
            map.insert(key.to_owned(), ProfileValue::Scalar(unquote(value)));
        }
    }
    Ok(map)
}

fn unquote(value: &str) -> String {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_owned()
    } else {
        value.to_owned()
    }
}

fn read_string(map: &HashMap<String, ProfileValue>, key: &str) -> Result<String, String> {
    match map.get(key) {
        Some(ProfileValue::Scalar(value)) if !value.trim().is_empty() => Ok(value.clone()),
        _ => Err(format!(
            "Agent profile field \"{key}\" must be a non-empty string."
        )),
    }
}

fn read_string_list(map: &HashMap<String, ProfileValue>, key: &str) -> Result<Vec<String>, String> {
    match map.get(key) {
        Some(ProfileValue::List(values)) => Ok(values.clone()),
        _ => Err(format!("Agent profile field \"{key}\" must be a list.")),
    }
}

fn read_positive_integer(map: &HashMap<String, ProfileValue>, key: &str) -> Result<u32, String> {
    let value = read_string(map, key)?;
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "Agent profile field \"{key}\" must be a positive integer."
        ));
    }
    let parsed: u32 = value
        .parse()
        .map_err(|_| format!("Agent profile field \"{key}\" must be a positive integer."))?;
    if parsed < 1 {
        return Err(format!(
            "Agent profile field \"{key}\" must be a positive integer."
        ));
    }
    Ok(parsed)
}
