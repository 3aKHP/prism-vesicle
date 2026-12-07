use std::collections::HashSet;

use serde::Serialize;
use serde_json::Value;

use crate::{
    COMPACT_CHECKPOINT_KIND,
    fields::{array, kind, nonempty, trim},
};

const HOST_INJECTED_USER_KINDS: &[&str] = &[
    "gate-resolution",
    "user-question-answer",
    "compact-summary",
    "background-process-results",
    "subagent-results",
    "quality-rewrite-feedback",
    "engine-handoff",
    "queued-user-message",
];

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSegmentation<'a> {
    pub bootstrap: &'a [Value],
    pub turns: Vec<SegmentedTurn<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontier: Option<SegmentedTurn<'a>>,
    pub inferred: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentedTurn<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logical_turn_id: Option<&'a str>,
    pub records: &'a [Value],
    pub rounds: Vec<SegmentedRound<'a>>,
    pub complete: bool,
    pub inferred: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentedRound<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_round_id: Option<&'a str>,
    pub records: &'a [Value],
    pub complete: bool,
}

pub fn segment_session(records: &[Value]) -> SessionSegmentation<'_> {
    let bootstrap_end = records
        .iter()
        .take_while(|record| record["role"] == "system" && !is_turn_relevant_system(record))
        .count();
    let (bootstrap, body) = records.split_at(bootstrap_end);
    let mut turns = Vec::new();
    let mut start = 0;
    for index in 1..body.len() {
        let previous = identity(&body[start], "logicalTurnId");
        let next = identity(&body[index], "logicalTurnId");
        let boundary = match (previous, next) {
            (Some(previous), Some(next)) => previous != next,
            _ => is_authored_prompt(&body[index]),
        };
        if boundary {
            turns.push(segment_turn(&body[start..index]));
            start = index;
        }
    }
    let mut frontier = None;
    if !body.is_empty() {
        let last = segment_turn(&body[start..]);
        if last.complete {
            turns.push(last);
        } else {
            frontier = Some(last);
        }
    }
    let inferred = turns.iter().chain(&frontier).any(|turn| turn.inferred);
    SessionSegmentation {
        bootstrap,
        turns,
        frontier,
        inferred,
    }
}

fn segment_turn(records: &[Value]) -> SegmentedTurn<'_> {
    let mut rounds = Vec::new();
    let mut start = 0;
    let mut round_id = identity(&records[0], "providerRoundId");
    let mut assistant_id = (records[0]["role"] == "assistant").then_some(round_id);
    for index in 1..records.len() {
        let next = identity(&records[index], "providerRoundId");
        let assistant = records[index]["role"] == "assistant";
        if matches!((round_id, next), (Some(a), Some(b)) if a != b)
            || (assistant
                && assistant_id.is_some_and(|previous| next.is_none() || previous != next))
        {
            rounds.push(segment_round(&records[start..index], round_id));
            start = index;
            round_id = None;
            assistant_id = None;
        }
        round_id = round_id.or(next);
        if assistant {
            assistant_id = Some(next);
        }
    }
    rounds.push(segment_round(&records[start..], round_id));
    let logical_turn_id = identity(&records[0], "logicalTurnId");
    SegmentedTurn {
        logical_turn_id,
        records,
        complete: rounds.last().is_some_and(|round| round.complete),
        rounds,
        inferred: logical_turn_id.is_none(),
    }
}

fn segment_round<'a>(
    records: &'a [Value],
    provider_round_id: Option<&'a str>,
) -> SegmentedRound<'a> {
    SegmentedRound {
        provider_round_id,
        records,
        complete: is_round_complete(records),
    }
}

pub fn is_round_complete(records: &[Value]) -> bool {
    let mut assistants = records
        .iter()
        .filter(|record| record["role"] == "assistant")
        .peekable();
    if assistants.peek().is_none() {
        return false;
    }
    let results: HashSet<_> = records.iter().filter_map(tool_result_id).collect();
    assistants
        .flat_map(tool_call_ids)
        .all(|id| results.contains(id))
}

pub fn tool_call_ids(record: &Value) -> impl Iterator<Item = &str> {
    array(&record["metadata"]["toolCalls"])
        .iter()
        .filter(move |_| record["role"] == "assistant")
        .filter_map(|call| nonempty(&call["id"]))
}

pub fn tool_result_id(record: &Value) -> Option<&str> {
    (record["role"] == "tool")
        .then(|| nonempty(&record["metadata"]["toolCallId"]))
        .flatten()
}

pub fn is_authored_prompt(record: &Value) -> bool {
    record["role"] == "user"
        && !HOST_INJECTED_USER_KINDS.contains(&kind(record))
        && record["content"]
            .as_str()
            .is_some_and(|content| !trim(content).is_empty())
}

fn is_turn_relevant_system(record: &Value) -> bool {
    matches!(
        kind(record),
        "validation"
            | "failed-turn"
            | COMPACT_CHECKPOINT_KIND
            | "compact-boundary"
            | "no-progress-breaker"
    )
}

fn identity<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    nonempty(&record["metadata"][key])
}
