use std::collections::{HashMap, HashSet};

use serde::Serialize;
use serde_json::{Map, Value, json};
use vesicle_session::{
    COMPACT_CHECKPOINT_KIND, SessionError, parse_compact_checkpoint, segment_session,
    tool_call_ids, tool_result_id,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplacementSelection {
    pub source_head_uuid: String,
    pub evicted_records: Vec<Value>,
    pub retained_records: Vec<Value>,
    pub evicted_logical_turn_ids: Vec<String>,
    pub evicted_provider_round_ids: Vec<String>,
    pub retained_logical_turn_ids: Vec<String>,
    pub retained_provider_round_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_summary: Option<String>,
}

pub fn select_replacement(records: &[Value]) -> Result<Option<ReplacementSelection>, SessionError> {
    let Some(head) = records
        .last()
        .and_then(|record| record["uuid"].as_str())
        .filter(|id| !id.is_empty())
    else {
        return Ok(None);
    };
    let (compactable, previous_summary) = compactable_history(records)?;
    let segmentation = segment_session(&compactable);
    let Some((newest, older)) = segmentation.turns.split_last() else {
        return Ok(None);
    };
    // Earlier ambiguous turns are reported by segmentation, but only an
    // uninterrupted prefix of whole, complete units can be summarized.
    let evicted_count: usize = if older.is_empty() {
        let mut complete = newest
            .rounds
            .iter()
            .enumerate()
            .filter(|(_, round)| round.complete);
        let Some((last_complete, _)) = complete.next_back() else {
            return Ok(None);
        };
        if complete.next_back().is_none() {
            return Ok(None);
        }
        newest.rounds[..last_complete]
            .iter()
            .take_while(|round| round.complete)
            .map(|round| round.records.len())
            .sum()
    } else {
        older
            .iter()
            .take_while(|turn| {
                turn.rounds.iter().all(|round| {
                    round.complete
                        || round.records.iter().all(|record| {
                            record["role"] == "user"
                                && matches!(
                                    record["metadata"]["kind"].as_str(),
                                    Some("skill-activation" | "skill-activation-reattach")
                                )
                        })
                })
            })
            .map(|turn| turn.records.len())
            .sum()
    };
    if evicted_count == 0 {
        return Ok(None);
    }

    let bootstrap_len = segmentation.bootstrap.len();
    let mut body = compactable.into_iter().skip(bootstrap_len);
    let evicted_records: Vec<_> = body.by_ref().take(evicted_count).collect();
    let retained_records: Vec<_> = body.collect();
    if crosses_tool_boundary(&evicted_records, &retained_records)
        || crosses_tool_boundary(&retained_records, &evicted_records)
    {
        return Ok(None);
    }
    Ok(Some(ReplacementSelection {
        source_head_uuid: head.into(),
        evicted_logical_turn_ids: unique_ids(&evicted_records, "logicalTurnId"),
        evicted_provider_round_ids: unique_ids(&evicted_records, "providerRoundId"),
        retained_logical_turn_ids: unique_ids(&retained_records, "logicalTurnId"),
        retained_provider_round_ids: unique_ids(&retained_records, "providerRoundId"),
        evicted_records,
        retained_records,
        previous_summary,
    }))
}

fn crosses_tool_boundary(call_records: &[Value], result_records: &[Value]) -> bool {
    let results: HashSet<_> = result_records.iter().filter_map(tool_result_id).collect();
    call_records
        .iter()
        .flat_map(tool_call_ids)
        .any(|id| results.contains(id))
}

fn compactable_history(records: &[Value]) -> Result<(Vec<Value>, Option<String>), SessionError> {
    let Some(index) = records
        .iter()
        .rposition(|record| record["metadata"]["kind"] == COMPACT_CHECKPOINT_KIND)
    else {
        let start = records
            .iter()
            .take_while(|record| record["role"] == "system")
            .count();
        return Ok((records[start..].to_vec(), None));
    };
    let record = &records[index];
    let checkpoint = parse_compact_checkpoint(&record["metadata"]["checkpoint"])?;
    let source = records[..index]
        .iter()
        .filter_map(|record| Some((record["uuid"].as_str()?, &record["metadata"])))
        .collect::<HashMap<_, _>>();
    let messages = checkpoint["replacementMessages"]
        .as_array()
        .expect("validated replacement");
    let retained = messages
        .iter()
        .filter(|message| {
            message["kind"] != "compact-summary" && message["kind"] != "skill-activation-reattach"
        })
        .enumerate()
        .map(|(i, message)| {
            let original = message["recordUuid"]
                .as_str()
                .and_then(|uuid| source.get(uuid).copied());
            rehydrate(record, message, i, original)
        });
    Ok((
        retained
            .chain(records[index + 1..].iter().cloned())
            .collect(),
        checkpoint["summary"]["text"].as_str().map(|summary| {
            summary
                .trim_start_matches(|ch: char| {
                    (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}'
                })
                .to_owned()
        }),
    ))
}

fn rehydrate(checkpoint: &Value, message: &Value, index: usize, original: Option<&Value>) -> Value {
    let mut metadata = Map::new();
    let mut copy = |source: &Value, from: &str, to: &str| {
        if let Some(value) = source.get(from) {
            metadata.insert(to.into(), value.clone());
        }
    };
    for key in ["kind", "usage", "images"] {
        copy(message, key, key);
    }
    if let Some(original) = original {
        for key in ["logicalTurnId", "providerRoundId"] {
            if original[key].is_string() {
                copy(original, key, key);
            }
        }
    }
    match message["role"].as_str() {
        Some("assistant") => {
            for key in [
                "engine",
                "model",
                "reasoningContent",
                "thinkingBlocks",
                "toolCalls",
                "webSearch",
                "providerState",
            ] {
                copy(message, key, key);
            }
        }
        Some("tool") => {
            for (from, to) in [
                ("toolCallId", "toolCallId"),
                ("toolOk", "ok"),
                ("toolFileEvent", "fileEvent"),
                ("toolWebEvent", "webEvent"),
                ("toolMcpEvent", "mcpEvent"),
                ("toolProcessEvent", "processEvent"),
                ("toolSkillEvent", "skillEvent"),
            ] {
                copy(message, from, to);
            }
        }
        _ => {}
    }
    let replacement_id = |index| {
        format!(
            "{}:replacement:{index}",
            checkpoint["uuid"].as_str().unwrap_or_default()
        )
    };
    let mut result = json!({
        "uuid": message.get("recordUuid").cloned().unwrap_or_else(|| json!(replacement_id(index))),
        "parentUuid": index.checked_sub(1).map_or_else(|| checkpoint["parentUuid"].clone(), |previous| json!(replacement_id(previous))),
        "ts": checkpoint["ts"], "sessionId": checkpoint["sessionId"], "role": message["role"], "content": message["content"],
    });
    if !metadata.is_empty() {
        result["metadata"] = Value::Object(metadata);
    }
    result
}

fn unique_ids(records: &[Value], key: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    records
        .iter()
        .filter_map(|record| record["metadata"][key].as_str())
        .filter(|id| !id.is_empty() && seen.insert(*id))
        .map(str::to_owned)
        .collect()
}
