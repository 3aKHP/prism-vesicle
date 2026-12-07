use serde_json::{Map, Value};

pub(crate) const ENGINES: &[&str] = &[
    "etl",
    "runtime",
    "evaluate",
    "weaver",
    "weaver-orch",
    "dyad",
    "stage",
];

pub(crate) fn kind(record: &Value) -> &str {
    record["metadata"]["kind"].as_str().unwrap_or_default()
}

pub(crate) fn in_set(value: &Value, choices: &[&str]) -> bool {
    value.as_str().is_some_and(|value| choices.contains(&value))
}

pub(crate) fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

pub(crate) fn trim(value: &str) -> &str {
    value.trim_matches(|ch: char| (ch.is_whitespace() && ch != '\u{85}') || ch == '\u{feff}')
}

pub(crate) fn integer(value: &Value, min: f64) -> bool {
    value
        .as_f64()
        .is_some_and(|n| n.is_finite() && n.fract() == 0.0 && n >= min)
}

pub(crate) fn array(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

pub(crate) fn array_of(value: &Value, valid: impl Fn(&Value) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(valid))
}

pub(crate) fn string_fields(value: &Value, keys: &[&str]) -> bool {
    keys.iter().all(|key| value[*key].is_string())
}

pub(crate) fn pick(value: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .filter_map(|&key| value.get(key).map(|v| (key.to_owned(), v.clone())))
        .collect()
}

pub(crate) fn put(target: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        target.insert(key.into(), value);
    }
}

pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::String(value) => !value.is_empty(),
        Value::Number(value) => value.as_f64() != Some(0.0),
        _ => true,
    }
}

// Replace in place to preserve the first insertion position (JavaScript Map).
pub(crate) fn upsert(items: &mut Vec<Value>, value: Value, same_key: impl Fn(&Value) -> bool) {
    if let Some(found) = items.iter_mut().find(|item| same_key(item)) {
        *found = value;
    } else {
        items.push(value);
    }
}
