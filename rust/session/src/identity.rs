use serde_json::Value;

use crate::{
    InspectError,
    fields::{array_of, in_set, integer, nonempty},
};

pub(super) fn validate(value: &Value) -> Result<(), InspectError> {
    let invalid = || InspectError::new("session.invalid_harness_identity");
    let object = value.as_object().ok_or_else(invalid)?;
    let fields = [
        "packId",
        "packVersion",
        "sourceCommit",
        "manifestSha256",
        "adapterId",
        "adapterVersion",
        "adapterHash",
    ];
    if object.len() != fields.len()
        || fields.iter().any(|key| {
            object
                .get(*key)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        })
    {
        return Err(invalid());
    }
    let pack_id = object["packId"].as_str().expect("validated string");
    if !pack_id.as_bytes()[0].is_ascii_lowercase()
        || !pack_id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        || !version(object["packVersion"].as_str().expect("validated string"))
        || !version(object["adapterVersion"].as_str().expect("validated string"))
        || !hash(&object["manifestSha256"])
        || !hash(&object["adapterHash"])
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn hash(value: &Value) -> bool {
    value.as_str().is_some_and(|value| {
        value.len() == 64
            && value
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    })
}

// Match the persisted Harness pattern, not a stricter SemVer interpretation:
// ^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$
fn version(value: &str) -> bool {
    let suffix = value.find(['-', '+']);
    let core = suffix.map_or(value, |position| &value[..position]);
    let parts: Vec<_> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
        && suffix.is_none_or(|position| {
            let suffix = &value[position + 1..];
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
        })
}

pub(super) fn validate_migration(value: &Value) -> Result<&Value, &'static str> {
    let object = value
        .as_object()
        .ok_or("Session migration record must be an object.")?;
    nonempty(&value["migratedAt"]).ok_or("Session migration record migratedAt is invalid.")?;
    let from = object
        .get("from")
        .ok_or("Session migration record from is missing.")?;
    if !from.is_null() {
        migration_identity(from)?;
    }
    let target = &value["to"];
    migration_identity(target)?;
    nonempty(&value["archivePath"]).ok_or("Session migration record archivePath is invalid.")?;
    let preflight = &value["preflight"];
    if !preflight.is_object() {
        return Err("Session migration record preflight is invalid.");
    }
    if !in_set(&preflight["verdict"], &["clean", "warning"]) {
        return Err("Session migration record preflight verdict is invalid.");
    }
    if !integer(&preflight["warningCount"], 0.0) {
        return Err("Session migration record preflight warningCount is invalid.");
    }
    if !array_of(&preflight["layers"], |layer| {
        in_set(layer, &["resume", "serializer", "invariant", "budget"])
    }) {
        return Err("Session migration record preflight layers are invalid.");
    }
    Ok(target)
}

fn migration_identity(value: &Value) -> Result<(), &'static str> {
    if !value.is_object() {
        return Err("Session migration identity must be an object.");
    }
    validate(value).map_err(|_| "Session migration identity fields are invalid.")
}
