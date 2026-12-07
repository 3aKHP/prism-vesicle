use serde_json::{Value, json};

use crate::{
    SessionError,
    fields::{array_of, in_set, integer, nonempty},
    identity,
    message_fields::{
        USAGE_KEYS, finite, json_safe, known_thinking, valid_image_fields, web_search,
    },
    provider_state,
};

pub(crate) const COMPACT_CHECKPOINT_KIND: &str = "compact-checkpoint-v1";
pub(crate) const NATIVE_KIND: &str = "provider-native-checkpoint";

pub(crate) fn parse_compact_checkpoint(source: &Value) -> Result<Value, SessionError> {
    if !source.is_object() {
        return Err(malformed("payload"));
    }
    if source["version"].as_f64() != Some(1.0) {
        let version = source["version"]
            .as_number()
            .map_or("unknown".into(), ToString::to_string);
        return Err(SessionError::new(
            "session.unsupported_compact_version",
            format!(
                "Session compact checkpoint version {version} is not supported by this version of Vesicle. Update Vesicle or resume from a session before the checkpoint."
            ),
        ));
    }
    for (field, choices) in [
        ("strategy", &["portable-summary"][..]),
        ("trigger", &["manual", "auto"][..]),
        ("phase", &["pre-turn", "mid-turn", "manual"][..]),
        (
            "reason",
            &[
                "requested",
                "soft-threshold",
                "hard-ceiling",
                "model-switch",
            ][..],
        ),
    ] {
        if !in_set(&source[field], choices) {
            return Err(malformed(field));
        }
    }
    let head = nonempty(&source["sourceHeadUuid"]).ok_or_else(|| malformed("sourceHeadUuid"))?;
    let created = &source["createdWith"];
    for key in ["providerId", "model", "engine"] {
        nonempty(&created[key]).ok_or_else(|| malformed(key))?;
    }
    let messages = source["replacementMessages"]
        .as_array()
        .ok_or_else(|| malformed("replacementMessages"))?
        .iter()
        .enumerate()
        .map(|(index, entry)| replacement(entry, index))
        .collect::<Result<Vec<_>, _>>()?;
    let summary = &source["summary"];
    let summary_text = nonempty(&summary["text"]).ok_or_else(|| malformed("summary.text"))?;
    if messages
        .iter()
        .filter(|message| message["kind"] == "compact-summary")
        .count()
        != 1
        || messages.first().is_none_or(|first| {
            first["kind"] != "compact-summary"
                || first["role"] != "user"
                || first["content"] != format!("[conversation summary]\n{summary_text}")
        })
    {
        return Err(malformed("replacement summary"));
    }
    let retained = &source["retained"];
    for (part, keys) in [
        (
            summary,
            ["evictedLogicalTurnIds", "evictedProviderRoundIds"],
        ),
        (retained, ["logicalTurnIds", "providerRoundIds"]),
    ] {
        for key in keys {
            if !array_of(&part[key], Value::is_string) {
                return Err(malformed(key));
            }
        }
    }
    let accounting = &source["accounting"];
    if !in_set(
        &accounting["beforeSource"],
        &["provider", "estimated", "unknown"],
    ) {
        return Err(malformed("beforeSource"));
    }
    let mut normalized = json!({
        "version": 1, "strategy": "portable-summary", "trigger": source["trigger"],
        "phase": source["phase"], "reason": source["reason"], "sourceHeadUuid": head,
        "createdWith": crate::fields::pick(created, &["providerId", "model", "engine"]),
        "replacementMessages": messages,
        "summary": crate::fields::pick(summary, &["text", "evictedLogicalTurnIds", "evictedProviderRoundIds"]),
        "retained": crate::fields::pick(retained, &["logicalTurnIds", "providerRoundIds"]),
        "accounting": {"beforeSource": accounting["beforeSource"]}
    });
    for key in [
        "contextWindow",
        "softTriggerTokens",
        "hardInputCeilingTokens",
        "beforeTokens",
        "projectedAfterTokens",
    ] {
        if let Some(value) = accounting.get(key) {
            if !integer(value, 0.0) {
                return Err(malformed(key));
            }
            normalized["accounting"][key] = value.clone();
        }
    }
    let native = &source["nativeProjection"];
    if let Some(native_head) = native["sourceHeadUuid"].as_str() {
        if native_head != head {
            return Err(SessionError::new(
                "session.invalid_compact_checkpoint",
                "Session compact checkpoint native projection source head does not match the portable projection.",
            ));
        }
        // The portable window stays usable if optional native state is stale or corrupt.
        if provider_state::validate(&native["state"]).is_ok() {
            normalized["nativeProjection"] =
                json!({"sourceHeadUuid": head, "state": native["state"]});
        }
    }
    Ok(normalized)
}

fn malformed(field: &str) -> SessionError {
    SessionError::new(
        "session.invalid_compact_checkpoint",
        format!("Session compact checkpoint {field} is malformed."),
    )
}

fn replacement(entry: &Value, index: usize) -> Result<Value, SessionError> {
    let label = format!("replacementMessages[{index}]");
    let fields = entry.as_object().ok_or_else(|| malformed(&label))?;
    let extras: &[&str] = match entry["role"].as_str() {
        Some("user") => &["images"],
        Some("assistant") => &[
            "reasoningContent",
            "thinkingBlocks",
            "toolCalls",
            "webSearch",
            "providerState",
            "engine",
            "model",
        ],
        Some("tool") => &[
            "toolCallId",
            "toolOk",
            "toolFileEvent",
            "toolWebEvent",
            "toolMcpEvent",
            "toolProcessEvent",
            "toolSkillEvent",
            "images",
        ],
        _ => return Err(malformed(&format!("{label}.role"))),
    };
    if !entry["content"].is_string()
        || (entry["role"] == "tool" && nonempty(&entry["toolCallId"]).is_none())
    {
        return Err(malformed(&label));
    }
    let mut message = entry.clone();
    for (name, value) in fields {
        if !["recordUuid", "role", "content", "usage", "kind"].contains(&name.as_str())
            && !extras.contains(&name.as_str())
        {
            return Err(SessionError::new(
                "session.invalid_compact_checkpoint",
                format!("Session compact checkpoint {label}.{name} is not supported."),
            ));
        }
        let valid = match name.as_str() {
            "toolOk" => value.is_boolean(),
            "toolCalls" => array_of(value, valid_tool_call),
            "thinkingBlocks" => array_of(value, |block| known_thinking(block) && json_safe(block)),
            "images" => array_of(value, valid_image),
            "usage" => valid_usage(value),
            "webSearch" => {
                message["webSearch"] =
                    web_search(value).ok_or_else(|| malformed(&format!("{label}.webSearch")))?;
                true
            }
            "providerState" => {
                provider_state::validate_for_projection(
                    value,
                    &format!("Session compact checkpoint {label}.providerState"),
                )?;
                true
            }
            "toolFileEvent" | "toolWebEvent" | "toolMcpEvent" | "toolProcessEvent"
            | "toolSkillEvent" => value.is_object() && json_safe(value),
            _ => value.is_string(),
        };
        if !valid {
            return Err(malformed(&format!("{label}.{name}")));
        }
    }
    Ok(message)
}

fn valid_tool_call(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| fields.len() == 3)
        && nonempty(&value["id"]).is_some()
        && nonempty(&value["name"]).is_some()
        && value["arguments"].is_string()
}

fn valid_image(value: &Value) -> bool {
    let keys = [
        "id",
        "path",
        "mediaType",
        "bytes",
        "sha256",
        "filename",
        "source",
        "sourcePath",
        "detail",
    ];
    value
        .as_object()
        .is_some_and(|fields| fields.keys().all(|key| keys.contains(&key.as_str())))
        && valid_image_fields(value)
        && value["path"]
            .as_str()
            .and_then(|path| path.strip_prefix(".vesicle/attachments/"))
            .is_some_and(|name| !name.is_empty() && name != ".." && !name.contains(['/', '\\']))
        && integer(&value["bytes"], 0.0)
        && identity::hash(&value["sha256"])
        && ["filename", "sourcePath"]
            .iter()
            .all(|key| value.get(*key).is_none_or(Value::is_string))
        && value
            .get("detail")
            .is_none_or(|v| in_set(v, &["auto", "high", "original"]))
}

fn valid_usage(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.iter().all(|(key, value)| {
            USAGE_KEYS.contains(&key.as_str())
                && if key == "providerDetails" {
                    value.is_object() && json_safe(value)
                } else {
                    finite(value) && value.as_f64().is_some_and(|n| n >= 0.0)
                }
        })
    })
}
