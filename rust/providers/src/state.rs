//! Owner-qualified durable provider state envelope matching `src/providers/shared/state.ts`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{ProviderError, ProviderErrorKind};

pub const PROVIDER_STATE_ENVELOPE_VERSION: u64 = 1;
pub const MAX_PROVIDER_STATE_ENVELOPE_BYTES: usize = 256 * 1024;
const MAX_PROVIDER_STATE_JSON_DEPTH: usize = 64;

const ENVELOPE_KEYS: [&str; 6] = [
    "version",
    "protocol",
    "providerId",
    "model",
    "endpointFingerprint",
    "payload",
];

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStateEnvelope {
    pub version: u64,
    pub protocol: String,
    pub provider_id: String,
    pub model: String,
    pub endpoint_fingerprint: String,
    pub payload: Value,
}

/// Validate provider-owned durable state without interpreting its payload.
pub fn parse_provider_state_envelope(
    value: &Value,
    label: &str,
) -> Result<ProviderStateEnvelope, String> {
    let Some(object) = value.as_object() else {
        return Err(format!("{label} is malformed: expected an object."));
    };
    for key in object.keys() {
        if !ENVELOPE_KEYS.contains(&key.as_str()) {
            return Err(format!("{label} is malformed: unknown field {key}."));
        }
    }
    let version = object.get("version").and_then(Value::as_u64);
    if version != Some(PROVIDER_STATE_ENVELOPE_VERSION) {
        let shown = object
            .get("version")
            .and_then(Value::as_f64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| "unknown".to_owned());
        return Err(format!(
            "{label} version {shown} is not supported by this version of Vesicle. Update Vesicle before resuming this provider state."
        ));
    }

    let protocol = require_bounded_string(object, "protocol", &format!("{label}.protocol"), 128)?;
    let provider_id =
        require_bounded_string(object, "providerId", &format!("{label}.providerId"), 256)?;
    let model = require_bounded_string(object, "model", &format!("{label}.model"), 256)?;
    let endpoint_fingerprint = require_bounded_string(
        object,
        "endpointFingerprint",
        &format!("{label}.endpointFingerprint"),
        512,
    )?;

    let payload = object
        .get("payload")
        .ok_or_else(|| format!("{label}.payload is not JSON-safe: missing payload."))?;
    validate_json_depth(payload, 0)
        .map_err(|reason| format!("{label}.payload is not JSON-safe: {reason}."))?;

    let envelope = ProviderStateEnvelope {
        version: PROVIDER_STATE_ENVELOPE_VERSION,
        protocol,
        provider_id,
        model,
        endpoint_fingerprint,
        payload: payload.clone(),
    };
    let encoded_len = serde_json::to_vec(&envelope)
        .map_err(|err| format!("{label} could not be serialized: {err}"))?
        .len();
    if encoded_len > MAX_PROVIDER_STATE_ENVELOPE_BYTES {
        return Err(format!(
            "{label} exceeds the {MAX_PROVIDER_STATE_ENVELOPE_BYTES}-byte durable-state limit."
        ));
    }
    Ok(envelope)
}

/// Build and validate an owner-qualified `ProviderStateEnvelope` as a JSON `Value`.
pub fn build_provider_state_envelope(
    protocol: &str,
    provider_id: &str,
    model: &str,
    endpoint_fingerprint: &str,
    payload: Value,
) -> Result<Value, ProviderError> {
    let mut raw = Map::new();
    raw.insert(
        "version".into(),
        Value::from(PROVIDER_STATE_ENVELOPE_VERSION),
    );
    raw.insert("protocol".into(), Value::from(protocol));
    raw.insert("providerId".into(), Value::from(provider_id));
    raw.insert("model".into(), Value::from(model));
    raw.insert(
        "endpointFingerprint".into(),
        Value::from(endpoint_fingerprint),
    );
    raw.insert("payload".into(), payload);

    let raw_value = Value::Object(raw);
    let validated = parse_provider_state_envelope(&raw_value, "Provider state").map_err(|msg| {
        ProviderError::new(ProviderErrorKind::MalformedResponse, msg).with_provider(provider_id)
    })?;
    serde_json::to_value(validated).map_err(|err| {
        ProviderError::new(
            ProviderErrorKind::MalformedResponse,
            format!("Failed to encode provider state: {err}"),
        )
        .with_provider(provider_id)
    })
}

fn require_bounded_string(
    object: &Map<String, Value>,
    key: &str,
    label: &str,
    max_len: usize,
) -> Result<String, String> {
    let Some(value) = object.get(key).and_then(Value::as_str) else {
        return Err(format!(
            "{label} must be a non-empty string of at most {max_len} characters."
        ));
    };
    if value.is_empty() || value.chars().count() > max_len {
        return Err(format!(
            "{label} must be a non-empty string of at most {max_len} characters."
        ));
    }
    Ok(value.to_owned())
}

fn validate_json_depth(value: &Value, depth: usize) -> Result<(), String> {
    match value {
        Value::Array(items) => {
            if depth >= MAX_PROVIDER_STATE_JSON_DEPTH {
                return Err(format!(
                    "exceeds the maximum depth of {MAX_PROVIDER_STATE_JSON_DEPTH}"
                ));
            }
            for item in items {
                validate_json_depth(item, depth + 1)?;
            }
        }
        Value::Object(map) => {
            if depth >= MAX_PROVIDER_STATE_JSON_DEPTH {
                return Err(format!(
                    "exceeds the maximum depth of {MAX_PROVIDER_STATE_JSON_DEPTH}"
                ));
            }
            for child in map.values() {
                validate_json_depth(child, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn valid_envelope(payload: Value) -> Value {
        json!({
            "version": 1,
            "protocol": "openai-responses",
            "providerId": "openai",
            "model": "gpt-5.6",
            "endpointFingerprint": "sha256:0000",
            "payload": payload,
        })
    }

    #[test]
    fn enforces_durable_envelope_size_depth_version_and_unknown_field_boundaries() {
        // Depth-64 scalar leaf is accepted (64 nested arrays around a primitive string).
        let mut depth_64_leaf = Value::String("leaf".into());
        for _ in 0..MAX_PROVIDER_STATE_JSON_DEPTH {
            depth_64_leaf = Value::Array(vec![depth_64_leaf]);
        }
        assert!(parse_provider_state_envelope(&valid_envelope(depth_64_leaf), "state").is_ok());

        // Depth-64 container (65 nested levels) is rejected.
        let mut depth_65 = Value::String("leaf".into());
        for _ in 0..=MAX_PROVIDER_STATE_JSON_DEPTH {
            depth_65 = Value::Array(vec![depth_65]);
        }
        let depth_err =
            parse_provider_state_envelope(&valid_envelope(depth_65), "state").unwrap_err();
        assert!(depth_err.contains("maximum depth"));

        // Over 256 KiB payload is rejected.
        let oversized = Value::String("x".repeat(MAX_PROVIDER_STATE_ENVELOPE_BYTES + 1));
        let size_err =
            parse_provider_state_envelope(&valid_envelope(oversized), "state").unwrap_err();
        assert!(size_err.contains("durable-state limit"));

        // Unknown top-level field is rejected.
        let mut with_unknown = valid_envelope(json!({}));
        with_unknown
            .as_object_mut()
            .unwrap()
            .insert("extra".into(), json!(true));
        let unknown_err = parse_provider_state_envelope(&with_unknown, "state").unwrap_err();
        assert!(unknown_err.contains("unknown field extra"));

        // Unsupported version is rejected.
        let mut bad_version = valid_envelope(json!({}));
        bad_version
            .as_object_mut()
            .unwrap()
            .insert("version".into(), json!(2));
        let ver_err = parse_provider_state_envelope(&bad_version, "state").unwrap_err();
        assert!(ver_err.contains("not supported"));
    }
}
