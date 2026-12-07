use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::SystemTime,
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    SessionError, SessionStore,
    append_store::head,
    fields::{in_set, pick, put, trim, truthy},
    load_session_records,
};

const TITLE: &str = "session-title";
const GENERATION: &str = "session-title-generation";
const USAGE: &str = "session-title-usage";
const MAX_ATTEMPTS: u64 = 3;
const COOLDOWN_MS: i64 = 5 * 60_000;
const CLAIM_MS: i64 = 10 * 60_000;

pub fn project_session_title(records: &[Value]) -> Option<Value> {
    metadata(records, TITLE).rev().find_map(|value| {
        let title = value["title"].as_str()?;
        if trim(title).is_empty() || !in_set(&value["source"], &["generated", "user"]) {
            return None;
        }
        let mut result = pick(value, &["title", "source"]);
        for key in ["firstUserUuid", "firstAssistantUuid"] {
            put(&mut result, key, value[key].as_str().map(Value::from));
        }
        Some(Value::Object(result))
    })
}

pub fn project_session_title_usage(records: &[Value]) -> Vec<Value> {
    metadata(records, USAGE)
        .filter_map(|value| normalize_usage(&value["usage"]))
        .collect()
}

fn normalize_usage(value: &Value) -> Option<Value> {
    let mut usage = pick(
        value,
        &[
            "inputTokens",
            "outputTokens",
            "totalTokens",
            "reasoningTokens",
            "effectiveTokens",
        ],
    );
    usage.retain(|_, number| {
        number
            .as_f64()
            .is_some_and(|n| (0.0..=1_000_000_000.0).contains(&n))
    });
    (!usage.is_empty()).then_some(Value::Object(usage))
}

fn metadata<'a>(
    records: &'a [Value],
    kind: &'static str,
) -> impl DoubleEndedIterator<Item = &'a Value> {
    records
        .iter()
        .map(|record| &record["metadata"])
        .filter(move |value| value["kind"] == kind && value["version"].as_f64() == Some(1.0))
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleGenerationState {
    pub attempts: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_until: Option<String>,
}

pub fn project_session_title_generation(records: &[Value]) -> TitleGenerationState {
    metadata(records, GENERATION)
        .rev()
        .find_map(|value| {
            let attempts = value["attempts"].as_f64().filter(|n| n.is_finite())?;
            Some(TitleGenerationState {
                attempts: attempts.floor().max(0.0),
                last_attempt_at: value["lastAttemptAt"].as_str().map(str::to_owned),
                failure_class: value["failureClass"].as_str().map(str::to_owned),
                retryable: value["retryable"].as_bool(),
                settled: value["settled"].as_bool(),
                claim_until: value["claimUntil"].as_str().map(str::to_owned),
            })
        })
        .unwrap_or_default()
}

pub fn sanitize_session_title(value: &str, max_width: usize) -> String {
    let clean: String = value
        .chars()
        .filter(|&ch| {
            !matches!(ch,
                '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' | '\u{61c}' |
                '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
                '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}'
            )
        })
        .collect();
    let quote = |ch| {
        matches!(
            ch,
            '"' | '\'' | '“' | '”' | '‘' | '’' | '`' | '「' | '」' | '『' | '』'
        )
    };
    let clean = trim(&clean)
        .trim_start_matches(quote)
        .trim_end_matches(quote);
    let mut result = String::new();
    let mut width = 0;
    for ch in clean
        .split_whitespace()
        .enumerate()
        .flat_map(|(index, word)| (index > 0).then_some(' ').into_iter().chain(word.chars()))
    {
        width += if ch <= '\u{ff}' { 1 } else { 2 };
        if width > max_width {
            break;
        }
        result.push(ch);
    }
    result.truncate(result.trim_end().len());
    result
}

pub fn first_turn(records: &[Value]) -> Option<(&Value, &Value)> {
    let user = records.iter().find(|record| {
        record["role"] == "user"
            && !truthy(&record["metadata"]["kind"])
            && record["content"]
                .as_str()
                .is_some_and(|content| !trim(content).is_empty())
    })?;
    let user_id = user["uuid"].as_str()?;
    let by_id: HashMap<_, _> = records
        .iter()
        .filter_map(|record| Some((record["uuid"].as_str()?, record)))
        .collect();
    let assistant = records.iter().find(|record| {
        record["role"] == "assistant"
            && !truthy(&record["metadata"]["kind"])
            && record["ts"].as_str() >= user["ts"].as_str()
            && !record["metadata"]["toolCalls"].is_array()
            && is_descendant(record, user_id, &by_id)
    })?;
    Some((user, assistant))
}

fn is_descendant(record: &Value, ancestor: &str, by_id: &HashMap<&str, &Value>) -> bool {
    let mut next = record["parentUuid"].as_str();
    let mut seen = HashSet::new();
    while let Some(id) = next {
        if id == ancestor {
            return true;
        }
        if !seen.insert(id) {
            break;
        }
        next = by_id
            .get(id)
            .and_then(|parent| parent["parentUuid"].as_str());
    }
    false
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum SessionTitleSource {
    User,
    Generated,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TitleClaim {
    pub claim_until: String,
    pub attempts: u64,
    pub first_user_uuid: String,
    pub first_assistant_uuid: String,
    pub user_content: String,
    pub assistant_content: String,
}

#[derive(Debug, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum TitleGenerationOutcome {
    Success {
        title: String,
        usage: Option<Value>,
    },
    Failure {
        failure_class: String,
        retryable: bool,
    },
    Cancelled,
}

pub fn set_session_title(root: &Path, id: &str, title: &str) -> Result<Value, SessionError> {
    let title = sanitize_session_title(title, 80);
    if title.is_empty() {
        return Err(SessionError::new(
            "session.empty_title",
            "Session title cannot be empty.",
        ));
    }
    let records = load_session_records(root, id)?;
    SessionStore::open(root, id)?.append(title_record(
        &title,
        SessionTitleSource::User,
        first_turn(&records),
    ))
}

pub fn reset_session_title_generation(root: &Path, id: &str) -> Result<Value, SessionError> {
    SessionStore::open(root, id)?
        .append(system(GENERATION, json!({"attempts": 0, "settled": false})))
}

pub fn try_claim_title_generation(
    root: &Path,
    id: &str,
    now_ms: i64,
) -> Result<Option<TitleClaim>, SessionError> {
    let records = load_session_records(root, id)?;
    if manual_title(&records) {
        return Ok(None);
    }
    let Some((user, assistant)) = first_turn(&records) else {
        return Ok(None);
    };
    let state = project_session_title_generation(&records);
    let time = |value: Option<String>| {
        value
            .and_then(|time| DateTime::parse_from_rfc3339(&time).ok())
            .map(|time| time.timestamp_millis())
    };
    if state.attempts >= MAX_ATTEMPTS as f64
        || state.settled == Some(true)
        || time(state.last_attempt_at).is_some_and(|last| now_ms < last.saturating_add(COOLDOWN_MS))
        || time(state.claim_until).is_some_and(|until| until > now_ms)
    {
        return Ok(None);
    }
    // A reset followed by another claim in the same millisecond must not revive the old claim.
    let previous: HashSet<_> = metadata(&records, GENERATION)
        .filter_map(|value| value["claimUntil"].as_str())
        .collect();
    let mut until = now_ms.saturating_add(CLAIM_MS);
    let claim_until = loop {
        let expiration = DateTime::from_timestamp_millis(until)
            .ok_or_else(|| {
                SessionError::new(
                    "session.invalid_title_time",
                    "Title claim time is out of range.",
                )
            })?
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        if !previous.contains(expiration.as_str()) {
            break expiration;
        }
        until += 1;
    };
    let attempts = state.attempts as u64;
    let record = system(
        GENERATION,
        json!({"attempts": attempts, "claimUntil": claim_until}),
    );
    match SessionStore::open(root, id)?.append_if_head(head(&records), record) {
        Ok(_) => Ok(Some(TitleClaim {
            claim_until,
            attempts,
            first_user_uuid: user["uuid"].as_str().unwrap_or_default().into(),
            first_assistant_uuid: assistant["uuid"].as_str().unwrap_or_default().into(),
            user_content: user["content"].as_str().unwrap_or_default().into(),
            assistant_content: assistant["content"].as_str().unwrap_or_default().into(),
        })),
        Err(error) if error.code == "session.head_changed" => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn complete_title_generation(
    root: &Path,
    id: &str,
    claim_until: &str,
    expected_attempts: u64,
    outcome: TitleGenerationOutcome,
) -> Result<bool, SessionError> {
    let records = load_session_records(root, id)?;
    let state = project_session_title_generation(&records);
    if manual_title(&records)
        || state.attempts != expected_attempts as f64
        || state.claim_until.as_deref() != Some(claim_until)
        || expected_attempts >= MAX_ATTEMPTS
    {
        return Ok(false);
    }
    let attempts = expected_attempts + 1;
    let now = DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut next = json!({"attempts": attempts, "lastAttemptAt": now});
    let mut appended = Vec::new();
    let failure = match outcome {
        TitleGenerationOutcome::Cancelled => return Ok(false),
        TitleGenerationOutcome::Failure { failure_class, .. } if failure_class == "cancelled" => {
            return Ok(false);
        }
        TitleGenerationOutcome::Failure {
            failure_class,
            retryable,
        } => Some((failure_class, retryable)),
        TitleGenerationOutcome::Success { title, usage } => {
            let cleaned = sanitize_session_title(&title, 80);
            if cleaned.is_empty() {
                Some((
                    if title.is_empty() { "empty" } else { "invalid" }.into(),
                    true,
                ))
            } else {
                appended.push(title_record(
                    &cleaned,
                    SessionTitleSource::Generated,
                    first_turn(&records),
                ));
                if let Some(usage) = usage.as_ref().and_then(normalize_usage) {
                    appended.push(system(USAGE, json!({"usage": usage})));
                }
                None
            }
        }
    };
    if let Some((class, retryable)) = failure {
        next["failureClass"] = json!(class);
        next["retryable"] = json!(retryable);
        if !retryable || attempts == MAX_ATTEMPTS {
            next["settled"] = json!(true);
        }
    } else {
        next["settled"] = json!(true);
        next["retryable"] = json!(false);
    }
    appended.push(system(GENERATION, next));
    match SessionStore::open(root, id)?.append_many_if_head(head(&records), appended) {
        Ok(_) => Ok(true),
        Err(error) if error.code == "session.head_changed" => Ok(false),
        Err(error) => Err(error),
    }
}

fn manual_title(records: &[Value]) -> bool {
    project_session_title(records).is_some_and(|title| title["source"] == "user")
}

fn title_record(title: &str, source: SessionTitleSource, turn: Option<(&Value, &Value)>) -> Value {
    let mut data = json!({"title": title, "source": source});
    if let Some((user, assistant)) = turn {
        data["firstUserUuid"] = user["uuid"].clone();
        data["firstAssistantUuid"] = assistant["uuid"].clone();
    }
    system(TITLE, data)
}

fn system(kind: &str, mut data: Value) -> Value {
    data["kind"] = json!(kind);
    data["version"] = json!(1);
    json!({"role": "system", "content": "", "metadata": data})
}
