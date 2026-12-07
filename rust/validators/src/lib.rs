mod cards;
mod packets;
mod structure;
mod workbench;

pub use cards::{validate_character_card, validate_scenario_card};
pub use packets::{validate_evaluate_report, validate_runtime_packet};
pub use workbench::{
    ARTIFACT_VALIDATOR_NAMES, ArtifactEntry, ArtifactPreview, PreviewContent, artifact_entry,
    build_artifact_revision_prompt, load_artifact_preview, preview_artifact_content,
    scan_artifacts, sort_artifacts,
};

use std::collections::BTreeSet;

use serde::Serialize;

use structure::{pattern, trim};

#[derive(Debug, Serialize)]
pub struct ValidationResult {
    pub ok: bool,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

impl ValidationResult {
    fn new(errors: Vec<String>, warnings: Vec<String>) -> Self {
        Self {
            ok: errors.is_empty(),
            errors,
            warnings,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ValidatorResult {
    pub name: &'static str,
    pub result: ValidationResult,
}

#[derive(Debug, Serialize)]
pub struct ValidationOutcome {
    pub ok: bool,
    pub results: Vec<ValidatorResult>,
}

impl ValidationOutcome {
    pub fn summary(&self) -> String {
        let mut lines = Vec::new();
        for entry in &self.results {
            let tag = if entry.result.ok { "PASS" } else { "FAIL" };
            lines.push(format!("[{tag}] {}", entry.name));
            for (label, messages) in [
                ("error", &entry.result.errors),
                ("warn", &entry.result.warnings),
            ] {
                lines.extend(
                    messages
                        .iter()
                        .map(|message| format!("  {label}: {message}")),
                );
            }
        }
        lines.join("\n")
    }
}

pub struct Validator {
    pub name: &'static str,
    pub applies: fn(&str) -> bool,
    pub run: fn(&str) -> ValidationResult,
}

const REGISTRY: [Validator; 4] = [
    Validator {
        name: "character-card",
        applies: is_character_card,
        run: validate_character_card,
    },
    Validator {
        name: "scenario-card",
        applies: is_scenario_card,
        run: validate_scenario_card,
    },
    Validator {
        name: "runtime-packet",
        applies: |text| text.contains("[!Neural Chain]") || text.contains("[Beat]"),
        run: validate_runtime_packet,
    },
    Validator {
        name: "evaluate-report",
        applies: |text| {
            pattern("Neuro-Integrity Report|Overall Verdict", "i")
                .find(text)
                .is_some()
        },
        run: validate_evaluate_report,
    },
];

pub fn known_validator_names() -> impl Iterator<Item = &'static str> {
    REGISTRY.iter().map(|validator| validator.name)
}

pub fn resolve_validators(names: &[impl AsRef<str>]) -> Result<Vec<&'static Validator>, String> {
    names
        .iter()
        .map(|name| {
            let name = name.as_ref();
            REGISTRY
                .iter()
                .find(|validator| validator.name == name)
                .ok_or_else(|| {
                    let known = known_validator_names().collect::<Vec<_>>().join(", ");
                    format!("Unknown validator \"{name}\". Known validators: {known}.")
                })
        })
        .collect()
}

fn applying(names: &[impl AsRef<str>], content: &str) -> Result<Vec<&'static Validator>, String> {
    Ok(resolve_validators(names)?
        .into_iter()
        .filter(|validator| (validator.applies)(content))
        .collect())
}

pub fn applicable_validators(
    names: &[impl AsRef<str>],
    content: &str,
) -> Result<Vec<&'static str>, String> {
    Ok(applying(names, content)?
        .into_iter()
        .map(|validator| validator.name)
        .collect())
}

pub fn validate_content(
    names: &[impl AsRef<str>],
    content: &str,
) -> Result<Option<ValidationOutcome>, String> {
    let results: Vec<_> = applying(names, content)?
        .into_iter()
        .map(|validator| ValidatorResult {
            name: validator.name,
            result: (validator.run)(content),
        })
        .collect();
    Ok((!results.is_empty()).then(|| ValidationOutcome {
        ok: results.iter().all(|entry| entry.result.ok),
        results,
    }))
}

fn classify_frontmatter(content: &str) -> (BTreeSet<&str>, &str) {
    let content = content.trim_start_matches(structure::is_space);
    if !content.starts_with("---") {
        return (BTreeSet::new(), "");
    }
    let Some((_, body)) = content.split_once('\n') else {
        return (BTreeSet::new(), "");
    };
    let mut rest = body;
    let mut keys = BTreeSet::new();
    for line in body.split_inclusive('\n') {
        rest = &rest[line.len()..];
        let line = trim(line);
        if line == "---" {
            return (keys, rest);
        }
        if let Some((key, _)) = line.split_once(':').filter(|(key, _)| !key.is_empty()) {
            keys.insert(trim(key));
        }
    }
    (keys, body)
}

pub fn frontmatter_keys(content: &str) -> BTreeSet<&str> {
    classify_frontmatter(content).0
}

fn is_character_card(content: &str) -> bool {
    let (keys, body) = classify_frontmatter(content);
    !keys.is_empty()
        && (["archetype", "age_gender", "inventory"]
            .iter()
            .any(|key| keys.contains(key))
            || cards::CHARACTER_SECTIONS
                .iter()
                .any(|section| body.contains(section)))
}

fn is_scenario_card(content: &str) -> bool {
    let keys = frontmatter_keys(content);
    ["scenario_name", "world_state", "beat_map"]
        .iter()
        .any(|key| keys.contains(key))
}

pub fn artifact_language_policy_warnings(module: &str, content: &str) -> Vec<String> {
    if pattern("不是[^。！？!?]{1,30}而是", "u")
        .find(content)
        .is_some()
    {
        vec![format!(
            "{module}: artifact text matches the prohibited “不是……而是……” contrast pattern (Rule zh-f1-not-x-but-y)."
        )]
    } else {
        Vec::new()
    }
}
