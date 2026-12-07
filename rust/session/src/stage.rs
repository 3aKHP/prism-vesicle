use serde_json::{Value, json};

use crate::fields::{in_set, pick, string_fields};

pub fn parse_stage_bootstrap(value: &Value) -> Option<Value> {
    if value["schema"] != "prism-stage-bootstrap/v1"
        || !in_set(
            &value["contextVersion"],
            &["stage-context/v1", "stage-context/v2"],
        )
        || !string_fields(value, &["renderedCharacterContext", "renderedOpening"])
    {
        return None;
    }
    let keys = &["path", "sha256"];
    let character = &value["character"];
    let scenario = &value["scenario"];
    if !string_fields(character, keys) || !string_fields(scenario, keys) {
        return None;
    }
    Some(json!({
        "schema": value["schema"], "contextVersion": value["contextVersion"],
        "renderedCharacterContext": value["renderedCharacterContext"], "renderedOpening": value["renderedOpening"],
        "character": pick(character, keys), "scenario": pick(scenario, keys)
    }))
}
