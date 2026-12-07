use std::collections::HashSet;

use crate::{ValidationResult, artifact_language_policy_warnings, structure::*};

pub const CHARACTER_SECTIONS: [&str; 7] = [
    "## Visual Cortex",
    "## Biography",
    "## Cognitive Stack",
    "## Instinct Protocol",
    "## Persona Topology",
    "## Narrative Engine",
    "## World Context",
];

pub fn validate_character_card(content: &str) -> ValidationResult {
    const FIELDS: [&str; 4] = ["name", "archetype", "age_gender", "inventory"];
    let warnings = artifact_language_policy_warnings("Module A", content);
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let (yaml, body, mapping) =
        match card_parts(&normalized, "Module A", " (expected leading --- block)") {
            Ok(parts) => parts,
            Err(error) => return ValidationResult::new(vec![error], warnings),
        };
    let mut errors = Vec::new();
    for field in mapping
        .keys()
        .filter(|field| !FIELDS.contains(&field.as_str()))
    {
        errors.push(format!(
            "Module A: YAML frontmatter field \"{field}\" is not allowed. Permitted fields: {}.",
            FIELDS.join(", ")
        ));
    }
    duplicate_fields("Module A", yaml, &mut errors);
    for field in FIELDS {
        validate_string("Module A", &mapping, field, &mut errors);
    }

    character_headings(body, &CHARACTER_SECTIONS, "section", &mut errors);
    if let Some(persona) = slice_section(body, "## Persona Topology", "## Narrative Engine") {
        const SUBSECTIONS: [&str; 3] = [
            "### Invariant Axes",
            "### Variant Axes",
            "### Boundary Conditions",
        ];
        character_headings(
            persona,
            &SUBSECTIONS,
            "Persona Topology subsection",
            &mut errors,
        );
        if let Some((_, after)) = persona.split_once(SUBSECTIONS[0]) {
            let end = pattern(r"\n#{2,3}\s", "")
                .find(after)
                .map_or(after.len(), |found| found.start());
            let count = list_items(&after[..end]);
            if count < 2 {
                errors.push(format!(
                    "Module A: Invariant Axes must have at least two entries, found {count}."
                ));
            }
        }
        let count = slice_section(persona, SUBSECTIONS[1], SUBSECTIONS[2]).map_or(0, list_items);
        if count < 3 {
            errors.push(format!(
                "Module A: Variant Axes must have at least three entries, found {count}."
            ));
        }
    }
    if let Some(boundary) = slice_section(body, "### Boundary Conditions", "## Narrative Engine")
        && pattern(r"^\s*[-*]\s+(?:\*\*)?Hard limit:(?:\*\*)?\s*\S", "im")
            .find(boundary)
            .is_none()
    {
        errors.push(
            "Module A: Boundary Conditions must contain a non-empty \"Hard limit:\" list item."
                .into(),
        );
    }
    errors.extend(leaked_tags(content).map(|tag| {
        format!(
            "Module A: L-System tag \"{tag}\" leaked into output. These are production-layer only."
        )
    }));
    ValidationResult::new(errors, warnings)
}

fn character_headings(body: &str, headings: &[&str], label: &str, errors: &mut Vec<String>) {
    let mut previous = None;
    for (heading, (matches, body)) in headings.iter().zip(markdown_headings(body, headings)) {
        match matches.as_slice() {
            [] if label == "section" => {
                errors.push(format!("Module A: missing mandatory section {heading}."))
            }
            [] => errors.push(format!(
                "Module A: Persona Topology is missing subsection {heading}."
            )),
            [range] => {
                if previous.is_some_and(|last| range.start <= last) {
                    errors.push(format!("Module A: {label} {heading} is out of order."));
                }
                previous = Some(range.start);
                if body.is_some_and(|body| trim(body).is_empty()) {
                    errors.push(format!("Module A: {label} {heading} is empty."));
                }
            }
            _ => errors.push(format!(
                "Module A: {label} {heading} must appear exactly once."
            )),
        }
    }
}

pub fn validate_scenario_card(content: &str) -> ValidationResult {
    const FIELDS: [&str; 4] = ["scenario_name", "tags", "world_state", "beat_map"];
    let mut warnings = artifact_language_policy_warnings("Module B", content);
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let (yaml, body, mapping) = match card_parts(&normalized, "Module B", "") {
        Ok(parts) => parts,
        Err(error) => return ValidationResult::new(vec![error], warnings),
    };
    let mut errors = Vec::new();
    for field in mapping
        .keys()
        .filter(|field| !FIELDS.contains(&field.as_str()))
    {
        errors.push(format!(
            "Module B: YAML frontmatter field \"{field}\" is not allowed."
        ));
    }
    duplicate_fields("Module B", yaml, &mut errors);
    duplicate_beat_fields(yaml, &mut errors);
    validate_string("Module B", &mapping, "scenario_name", &mut errors);
    if !mapping
        .get("tags")
        .and_then(Value::as_array)
        .is_some_and(|tags| !tags.is_empty() && tags.iter().all(nonempty_string))
    {
        errors.push("Module B: YAML field \"tags\" must be a non-empty list of strings.".into());
    }
    match mapping.get("world_state").and_then(Value::as_str) {
        Some(state) if !trim(state).is_empty() => {
            if !inline_world_state(yaml) || state.contains(['\r', '\n']) {
                errors.push(
                    "Module B: \"world_state\" must be an ordinary single-line string.".into(),
                );
            }
        }
        _ => errors.push("Module B: YAML field \"world_state\" must be a non-empty string.".into()),
    }
    validate_beats(mapping.get("beat_map"), &mut errors, &mut warnings);
    scenario_body(body, &mut errors);
    errors.extend(
        leaked_tags(content)
            .map(|tag| format!("Module B: L-System tag \"{tag}\" leaked into output.")),
    );
    ValidationResult::new(errors, warnings)
}

fn card_parts<'a>(
    text: &'a str,
    module: &str,
    hint: &str,
) -> Result<(&'a str, &'a str, Mapping), String> {
    let (yaml, body) = split_frontmatter(text)
        .ok_or_else(|| format!("{module}: YAML frontmatter is missing or malformed{hint}."))?;
    let mapping = parse_yaml(yaml).map_err(|error| format!("{module}: YAML {error}"))?;
    Ok((yaml, body, mapping))
}

fn duplicate_fields(module: &str, yaml: &str, errors: &mut Vec<String>) {
    errors.extend(
        duplicate_keys(yaml)
            .into_iter()
            .map(|field| format!("{module}: YAML frontmatter field \"{field}\" is duplicated.")),
    );
}

fn validate_string(module: &str, mapping: &Mapping, field: &str, errors: &mut Vec<String>) {
    match mapping.get(field) {
        None => errors.push(format!(
            "{module}: required YAML field \"{field}\" is missing."
        )),
        Some(value) if !nonempty_string(value) => errors.push(format!(
            "{module}: YAML field \"{field}\" must be a non-empty string."
        )),
        _ => {}
    }
}

fn inline_world_state(yaml: &str) -> bool {
    let mut lines = yaml.lines();
    let Some(state) = lines.find_map(|line| line.strip_prefix("world_state:")) else {
        return false;
    };
    let state = trim(state);
    !state.is_empty()
        && !matches!(state, "|" | "|-" | "|+" | ">" | ">-" | ">+")
        && lines
            .find(|line| !trim(line).is_empty())
            .is_none_or(|line| !line.starts_with([' ', '\t']))
}

fn duplicate_beat_fields(yaml: &str, errors: &mut Vec<String>) {
    let root = pattern(r"^[A-Za-z_][A-Za-z0-9_]*:", "");
    let item = pattern(r"^\s*-\s+([A-Za-z_][A-Za-z0-9_]*):", "");
    let field = pattern(r"^\s+([A-Za-z_][A-Za-z0-9_]*):", "");
    let mut lines = yaml.lines();
    if !lines.any(|line| line.trim_end_matches(is_space) == "beat_map:") {
        return;
    }
    let mut beat = 0;
    let mut fields = HashSet::new();
    for line in lines {
        if root.find(line).is_some() {
            break;
        }
        if let Some(name) = item.find(line).and_then(|found| found.group(1)) {
            beat += 1;
            fields.clear();
            fields.insert(&line[name]);
        } else if beat > 0
            && let Some(name) = field.find(line).and_then(|found| found.group(1))
        {
            let name = &line[name];
            if !fields.insert(name) {
                errors.push(format!(
                    "Module B: beat {beat} field \"{name}\" is duplicated."
                ));
            }
        }
    }
}

fn integer(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) if number.is_finite() && number.fract() == 0.0 => Some(*number),
        _ => None,
    }
}

fn display_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                _ => display_value(item),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Number(number) => display_number(*number),
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
    }
}

fn validate_beats(beats: Option<&Value>, errors: &mut Vec<String>, warnings: &mut Vec<String>) {
    const FIELDS: [&str; 4] = [
        "label",
        "tension_target",
        "variant_config",
        "pivot_condition",
    ];
    let Some(beats) = beats.and_then(Value::as_array) else {
        errors.push("Module B: beat_map must be a YAML list.".into());
        return;
    };
    if !(3..=5).contains(&beats.len()) {
        errors.push(format!(
            "Module B: beat_map must have 3–5 beats, found {}.",
            beats.len()
        ));
    }
    for (index, beat) in beats.iter().enumerate() {
        let index = index + 1;
        let Some(beat) = beat.as_object() else {
            errors.push(format!("Module B: beat {index} must be a YAML mapping."));
            continue;
        };
        let unknown: Vec<_> = beat
            .keys()
            .map(String::as_str)
            .filter(|field| !FIELDS.contains(field))
            .collect();
        if !unknown.is_empty() {
            errors.push(format!(
                "Module B: beat {index} has unknown fields: {}.",
                unknown.join(", ")
            ));
        }
        let missing: Vec<_> = FIELDS
            .into_iter()
            .filter(|field| !beat.contains_key(*field))
            .collect();
        if !missing.is_empty() {
            errors.push(format!(
                "Module B: beat {index} is missing fields: {}.",
                missing.join(", ")
            ));
            continue;
        }
        for field in ["label", "variant_config", "pivot_condition"] {
            if !nonempty_string(&beat[field]) {
                errors.push(format!(
                    "Module B: beat {index} field \"{field}\" must be a non-empty string."
                ));
            }
        }
        let tension = &beat["tension_target"];
        if !integer(tension).is_some_and(|number| (0.0..=100.0).contains(&number)) {
            errors.push(format!(
                "Module B: beat \"{}\" has tension_target {} (must be integer 0–100).",
                display_value(&beat["label"]),
                display_value(tension)
            ));
        }
    }
    if beats.len() >= 2 {
        let tensions: Vec<_> = beats
            .iter()
            .filter_map(|beat| {
                beat.as_object()
                    .and_then(|beat| beat.get("tension_target"))
                    .and_then(integer)
            })
            .collect();
        if tensions.windows(2).all(|pair| pair[1] > pair[0]) {
            warnings.push("Module B: tension trajectory is strictly monotonic; at least one beat should descend or stall.".into());
        }
    }
}

fn scenario_body(body: &str, errors: &mut Vec<String>) {
    let (opening, comment) = body
        .split_once("<!--")
        .map_or((body, None), |(opening, rest)| {
            (opening, rest.split_once("-->").map(|(comment, _)| comment))
        });
    if trim(opening).is_empty() {
        errors.push("Module B: visible opening paragraph is empty.".into());
    }
    let Some(comment) = comment else {
        errors.push("Module B: complete HTML comment block is missing.".into());
        return;
    };
    let headings = ["## Scene Premise", "## Neural State", "## User Role"];
    let mut previous = None;
    for (heading, (matches, body)) in headings
        .into_iter()
        .zip(markdown_headings(comment, &headings))
    {
        let [range] = matches.as_slice() else {
            errors.push(format!(
                "Module B: HTML comment must contain exactly one \"{heading}\" section."
            ));
            continue;
        };
        if previous.is_some_and(|last| range.start <= last) {
            errors.push(format!(
                "Module B: HTML comment section \"{heading}\" is out of order."
            ));
        }
        previous = Some(range.start);
        if body.is_some_and(|body| trim(body).is_empty()) {
            errors.push(format!(
                "Module B: HTML comment section \"{heading}\" is empty."
            ));
        }
    }
}
