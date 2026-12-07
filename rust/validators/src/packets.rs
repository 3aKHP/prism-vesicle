use crate::{ValidationResult, structure::*};

const RUNTIME_MARKERS: [&str; 5] = ["[Beat]", "[Tension]", "[Char]", "[Scene]", "[Turn]"];
const STAGE_MARKERS: [&str; 6] = [
    "【Status】",
    "[Space-Time]",
    "[Physical]",
    "[Psychology]",
    "[Beat]",
    "[Impression]",
];

pub fn validate_runtime_packet(content: &str) -> ValidationResult {
    let stage = standalone_marker(
        content,
        STAGE_MARKERS
            .into_iter()
            .filter(|marker| *marker != "[Beat]"),
    );
    let (owner, fields, markers) = if stage {
        (
            "Stage",
            ["Perception", "Instinct", "State", "Strategy"],
            &STAGE_MARKERS[..],
        )
    } else {
        (
            "Runtime",
            ["Perception", "Instinct", "State", "Decision"],
            &RUNTIME_MARKERS[..],
        )
    };
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let tail = neural_chain(content, owner, &fields, &mut errors, &mut warnings).unwrap_or(content);
    packet_tail(tail, owner, markers, &mut errors);
    if stage
        && standalone_marker(
            content,
            RUNTIME_MARKERS
                .into_iter()
                .filter(|marker| *marker != "[Beat]"),
        )
    {
        errors.push("Stage: packet mixes Stage and Runtime HUD markers.".into());
    }
    errors.extend(
        leaked_tags(content)
            .map(|tag| format!("{owner}: L-System tag \"{tag}\" leaked into the packet.")),
    );
    ValidationResult::new(errors, warnings)
}

fn neural_chain<'a>(
    content: &'a str,
    owner: &str,
    fields: &[&str],
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> Option<&'a str> {
    let Some(after) = content.trim_start_matches(is_space).strip_prefix("<!--") else {
        errors.push(format!(
            "{owner}: Part 1 must begin with a Hidden Neural Chain HTML comment."
        ));
        return None;
    };
    let Some((comment, tail)) = after.split_once("-->") else {
        errors.push(format!(
            "{owner}: Hidden Neural Chain HTML comment is not closed."
        ));
        return None;
    };
    if pattern(r"^\s*\[!Neural Chain\]\s*$", "m")
        .find(comment)
        .is_none()
    {
        errors.push(format!(
            "{owner}: Hidden Neural Chain block ([!Neural Chain]) is missing."
        ));
    }
    let mut previous = None;
    for field in fields {
        let matcher = pattern(&format!(r"^{field}:\s*\S.*$"), "m");
        let mut matches = matcher.find_iter(comment);
        match (matches.next(), matches.next()) {
            (Some(found), None) => {
                if previous.is_some_and(|last| found.start() <= last) {
                    errors.push(format!(
                        "{owner}: Neural Chain field \"{field}:\" is out of order."
                    ));
                }
                previous = Some(found.start());
            }
            _ => warnings.push(format!(
                "{owner}: Neural Chain must contain exactly one non-empty \"{field}:\" line."
            )),
        }
    }
    Some(tail)
}

fn packet_tail(tail: &str, owner: &str, markers: &[&str], errors: &mut Vec<String>) {
    let mut previous = None;
    let mut prose_start = None;
    let mut hud_start = tail.len();
    for marker in markers {
        let suffix = if *marker == "【Status】" {
            r"[ \t]*"
        } else {
            r"[ \t]*\S.*"
        };
        let matcher = pattern(&format!(r"^[ \t]*{}{suffix}$", escape_regex(marker)), "m");
        let mut matches = matcher.find_iter(tail);
        let (Some(found), None) = (matches.next(), matches.next()) else {
            errors.push(format!(
                "{owner}: Dynamic HUD must contain exactly one non-empty {marker} line."
            ));
            continue;
        };
        hud_start = hud_start.min(found.start());
        if previous.is_some_and(|last| found.start() <= last) {
            errors.push(format!(
                "{owner}: Dynamic HUD marker {marker} is out of order."
            ));
        }
        previous = Some(found.start());
        prose_start = Some(prose_start.map_or(found.end(), |last: usize| last.max(found.end())));
    }
    if prose_start.is_some() && !trim(&tail[..hud_start]).is_empty() {
        errors.push(format!(
            "{owner}: content appears between Part 1 and the Dynamic HUD."
        ));
    }
    if prose_start.is_none_or(|start| trim(&tail[start..]).is_empty()) {
        errors.push(format!("{owner}: Part 3 prose content is empty."));
    }
}

fn standalone_marker<'a>(content: &str, mut markers: impl Iterator<Item = &'a str>) -> bool {
    markers.any(|marker| {
        pattern(&format!(r"^[ \t]*{}(?:[ \t]|$)", escape_regex(marker)), "m")
            .find(content)
            .is_some()
    })
}

pub fn validate_evaluate_report(content: &str) -> ValidationResult {
    let headings = [
        "## 1. Executive Summary",
        "## 2. Dimension Scores",
        "## 3. Detailed Findings",
        "## 4. Issue List",
        "## 5. Optimization Recommendations",
    ];
    let mut errors = Vec::new();
    if pattern(
        r"^\*\*Overall Verdict:\*\*\s*(PASS|CONDITIONAL|FAIL)\s*$",
        "im",
    )
    .find_iter(content)
    .count()
        != 1
    {
        errors.push("Evaluate: report must contain exactly one independent \"**Overall Verdict:**\" line with PASS / CONDITIONAL / FAIL.".into());
    }
    let mut previous = None;
    for (heading, (matches, body)) in headings
        .into_iter()
        .zip(markdown_headings(content, &headings))
    {
        let [range] = matches.as_slice() else {
            errors.push(format!(
                "Evaluate: report must contain exactly one section \"{heading}\"."
            ));
            continue;
        };
        if previous.is_some_and(|last| range.start <= last) {
            errors.push(format!(
                "Evaluate: report section \"{heading}\" is out of order."
            ));
        }
        previous = Some(range.start);
        if body.is_some_and(|body| trim(body).is_empty()) {
            errors.push(format!("Evaluate: report section \"{heading}\" is empty."));
        }
    }
    ValidationResult::new(errors, Vec::new())
}
