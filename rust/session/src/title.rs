use serde_json::Value;

use crate::fields::{in_set, pick, put, trim};

pub(crate) fn project_session_title(records: &[Value]) -> Option<Value> {
    metadata(records, "session-title").rev().find_map(|value| {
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

pub(crate) fn project_session_title_usage(records: &[Value]) -> Vec<Value> {
    metadata(records, "session-title-usage")
        .filter_map(|value| {
            let mut usage = pick(
                &value["usage"],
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
        })
        .collect()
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
