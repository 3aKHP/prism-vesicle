use std::collections::{BTreeMap, BTreeSet};

use regress::{Flags, Regex};
use serde_json::{Map, Value};

use crate::{
    Inventory,
    manifest::{hash, version},
    profile::{nonempty, strings},
};

const INVALID: &str = "harness.invalid_quality_contract";
const DOCUMENT: &str = "quality-detector/document-metrics@1";
const JUDGE: &str = "quality-judge/anti-ai-flavor@1";
const REWRITE: &str = "quality-policy/semantic-rewrite@1";
const MODULE: &str = "anti-ai-flavor";
const METRICS: usize = 64;
type Object = Map<String, Value>;

pub(super) fn verify_quality(
    inventory: &Inventory,
    manifest_path: &str,
    manifest: &Value,
) -> Result<(), &'static str> {
    exact(
        manifest,
        &[
            "schema",
            "module",
            "version",
            "primaryLanguage",
            "sourceRepository",
            "sourceCommit",
            "sourceState",
            "sourceHash",
            "moduleInputHash",
            "compilerHash",
            "ruleCount",
            "projectionCounts",
            "requiredCapabilities",
            "preprocessing",
            "sources",
            "corpora",
            "artifacts",
        ],
    )?;
    let (root, _) = manifest_path.rsplit_once('/').ok_or(INVALID)?;
    let domain = strings(&manifest["requiredCapabilities"]).ok_or(INVALID)?;
    let language = nonempty(&manifest["primaryLanguage"]).ok_or(INVALID)?;
    if manifest["sourceState"] != "clean"
        || !domain.contains("quality-guard/anti-ai-flavor@1")
        || !nonempty(&manifest["version"]).is_some_and(version)
        || !["sourceRepository", "sourceCommit"]
            .iter()
            .all(|key| nonempty(&manifest[*key]).is_some())
        || !["sourceHash", "moduleInputHash", "compilerHash"]
            .iter()
            .all(|key| nonempty(&manifest[*key]).is_some_and(hash))
        || !positive(&manifest["ruleCount"])
    {
        return Err(INVALID);
    }
    let counts = exact(
        &manifest["projectionCounts"],
        &["guidance", "detector", "judge", "replacement"],
    )?;
    if counts.values().any(|count| count.as_u64().is_none()) {
        return Err(INVALID);
    }
    preprocessing(&manifest["preprocessing"])?;
    let mut sources = BTreeSet::new();
    for source in manifest["sources"].as_array().ok_or(INVALID)? {
        if !sources.insert(nonempty(&source["id"]).ok_or(INVALID)?)
            || nonempty(&source["status"]).is_none()
        {
            return Err(INVALID);
        }
    }
    let artifacts = manifest["artifacts"].as_object().ok_or(INVALID)?;
    for (path, value) in artifacts {
        if path.split('/').any(|part| !component(part)) {
            return Err(INVALID);
        }
        let digest = nonempty(value).filter(|value| hash(value)).ok_or(INVALID)?;
        if inventory
            .manifest()
            .assets
            .get(&format!("{root}/{path}"))
            .map(String::as_str)
            != Some(digest)
        {
            return Err("harness.quality_artifact_hash_mismatch");
        }
    }
    for (name, value) in manifest["corpora"].as_object().ok_or(INVALID)? {
        exact(value, &["cases", "hash"])?;
        if !positive(&value["cases"])
            || artifacts.get(&format!("calibration/{name}.jsonl")) != Some(&value["hash"])
        {
            return Err(INVALID);
        }
    }
    let read = |path: &str| {
        let source = artifacts
            .get(path)
            .and_then(|_| inventory.asset(&format!("{root}/{path}")))
            .ok_or(INVALID)?;
        serde_json::from_slice::<Value>(source).map_err(|_| INVALID)
    };
    let mut schemas = vec![
        ("rule-pack", "Rule Pack Manifest v1"),
        ("detector-rules", "Detector Rules v1"),
        ("host-conformance-case", "Rule Host Conformance Case v1"),
    ];
    if domain.contains(JUDGE) {
        schemas.extend([
            ("judge-rules", "Judge Rules v1"),
            ("judge-result", "Judge Result v1"),
        ]);
    }
    if domain.contains(REWRITE) {
        schemas.push(("semantic-rewrite-policy", "Semantic Rewrite Policy v1"));
    }
    for (name, title) in schemas {
        let schema = read(&format!("schemas/{name}.schema.json"))?;
        check_schema(name, title, &schema)?;
    }
    let mut detector_ids = BTreeSet::new();
    let mut patterns = 0;
    let mut judge_rules = BTreeMap::new();
    for path in artifacts.keys() {
        if projection_path(path, "detector-rules.") {
            let detector = read(path)?;
            let (language, rules) = projection(&detector, "detector-rules/v1")?;
            for rule in rules {
                exact(
                    rule,
                    &[
                        "id", "tier", "lang", "title", "severity", "maturity", "targets",
                        "matcher", "source",
                    ],
                )?;
                rule_metadata(rule)?;
                if rule["lang"] != language || nonempty(&rule["tier"]).is_none() {
                    return Err(INVALID);
                }
                let id = nonempty(&rule["id"]).ok_or(INVALID)?;
                if !detector_ids.insert(id.to_owned()) {
                    return Err(INVALID);
                }
                patterns += matcher(&rule["matcher"], domain.contains(DOCUMENT))?;
                if patterns > METRICS {
                    return Err(INVALID);
                }
            }
        } else if domain.contains(JUDGE) && projection_path(path, "judge-rules.") {
            let judge = read(path)?;
            let (_, rules) = projection(&judge, "judge-rules/v1")?;
            for rule in rules {
                exact(
                    rule,
                    &[
                        "id", "title", "severity", "maturity", "targets", "source", "evidence",
                    ],
                )?;
                rule_metadata(rule)?;
                let id = nonempty(&rule["id"]).ok_or(INVALID)?;
                let evidence = &rule["evidence"];
                exact(evidence, &["mode", "minCodePoints", "maxCodePoints"])?;
                if !id.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                }) || evidence["mode"] != "exact-substring"
                    || !positive(&evidence["minCodePoints"])
                    || evidence["maxCodePoints"].as_u64().is_none_or(|max| {
                        max > 512
                            || evidence["minCodePoints"]
                                .as_u64()
                                .is_none_or(|min| min > max)
                    })
                {
                    return Err(INVALID);
                }
                let stable = rule["maturity"] == "stable"
                    && strings(&rule["targets"])
                        .is_some_and(|types| types.contains("narrative-prose"));
                if judge_rules.insert(id.to_owned(), stable).is_some() {
                    return Err(INVALID);
                }
            }
        }
    }
    if counts["detector"].as_u64() != Some(detector_ids.len() as u64) {
        return Err(INVALID);
    }
    if domain.contains(JUDGE) {
        let rubric = format!("judge-rubric.{language}.md");
        let rubric = artifacts
            .get(&rubric)
            .and_then(|_| inventory.asset(&format!("{root}/{rubric}")))
            .and_then(|source| std::str::from_utf8(source).ok());
        if judge_rules.is_empty()
            || counts["judge"].as_u64() != Some(judge_rules.len() as u64)
            || rubric.is_none_or(|text| text.trim().is_empty())
        {
            return Err(INVALID);
        }
    }
    if domain.contains(REWRITE) {
        if !domain.contains(JUDGE) {
            return Err(INVALID);
        }
        rewrite(&read("data/semantic-rewrite-policy.json")?, &judge_rules)?;
    }
    Ok(())
}

fn exact<'a>(value: &'a Value, names: &[&str]) -> Result<&'a Object, &'static str> {
    let object = value.as_object().ok_or(INVALID)?;
    if names.len() != object.len() || names.iter().any(|name| !object.contains_key(*name)) {
        return Err(INVALID);
    }
    Ok(object)
}

fn allowed(value: &Value, names: &[&str]) -> Result<(), &'static str> {
    if value
        .as_object()
        .is_none_or(|object| object.keys().any(|key| !names.contains(&key.as_str())))
    {
        return Err(INVALID);
    }
    Ok(())
}

fn component(value: &str) -> bool {
    !matches!(value, "" | "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn positive(value: &Value) -> bool {
    value.as_u64().is_some_and(|value| value > 0)
}

fn projection_path(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .and_then(|value| value.strip_suffix(".json"))
        .is_some_and(|locale| {
            !locale.is_empty()
                && locale
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn projection<'a>(
    document: &'a Value,
    schema: &str,
) -> Result<(&'a str, &'a [Value]), &'static str> {
    exact(document, &["schema", "module", "language", "rules"])?;
    if document["schema"] != schema || document["module"] != MODULE {
        return Err(INVALID);
    }
    let language = nonempty(&document["language"]).ok_or(INVALID)?;
    let items = document["rules"]
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or(INVALID)?;
    Ok((language, items))
}

fn preprocessing(source: &Value) -> Result<(), &'static str> {
    exact(
        source,
        &[
            "line_endings",
            "unicode_normalization",
            "offset_basis",
            "protected_regions",
        ],
    )?;
    let regions = BTreeSet::from([
        "markdown-fenced-code",
        "markdown-blockquote",
        "html-comment",
        "prism-hud",
        "host-provided-ranges",
    ]);
    if source["line_endings"] != "LF"
        || source["unicode_normalization"] != "NFC"
        || source["offset_basis"] != "normalized-candidate"
        || strings(&source["protected_regions"]) != Some(regions)
    {
        return Err(INVALID);
    }
    Ok(())
}

fn rule_metadata(rule: &Value) -> Result<(), &'static str> {
    if ["id", "title", "severity", "source"]
        .iter()
        .any(|key| nonempty(&rule[*key]).is_none())
        || !matches!(rule["maturity"].as_str(), Some("stable" | "experimental"))
        || strings(&rule["targets"]).is_none()
    {
        return Err(INVALID);
    }
    Ok(())
}

fn matcher(source: &Value, document_metrics: bool) -> Result<usize, &'static str> {
    if !matches!(
        source["unit"].as_str(),
        Some("candidate" | "paragraph" | "sentence")
    ) {
        return Err(INVALID);
    }
    match source["kind"].as_str() {
        Some("literal") => {
            exact(source, &["kind", "unit", "value"])?;
            nonempty(&source["value"]).ok_or(INVALID)?;
            Ok(0)
        }
        Some("regex") => {
            allowed(source, &["kind", "unit", "value", "flags"])?;
            pattern(source, false)?;
            Ok(0)
        }
        Some("metric") => {
            exact(source, &["kind", "unit", "metric"])?;
            metric(&source["metric"], document_metrics)
        }
        _ => Err(INVALID),
    }
}

fn metric(value: &Value, document_metrics: bool) -> Result<usize, &'static str> {
    let signal = nonempty(&value["signal"]).ok_or(INVALID)?;
    if !matches!(
        value["operator"].as_str(),
        Some("gte" | "gt" | "lte" | "lt")
    ) || value["threshold"]
        .as_f64()
        .is_none_or(|value| !value.is_finite())
    {
        return Err(INVALID);
    }
    if signal == "em_dash_per_100_chars" {
        exact(value, &["signal", "operator", "threshold"])?;
        return Ok(0);
    }
    if value["excludeDialogue"] != true || !positive(&value["minimumMatches"]) {
        return Err(INVALID);
    }
    if signal == "period_per_100_chars" {
        exact(
            value,
            &[
                "signal",
                "operator",
                "threshold",
                "minimumMatches",
                "excludeDialogue",
            ],
        )?;
        return Ok(0);
    }
    if !document_metrics
        || !matches!(
            signal,
            "micro_action_per_1000_chars"
                | "action_list_verbs_per_paragraph"
                | "cliche_per_1000_chars"
                | "metaphor_markers_per_1000_chars"
                | "reasoning_chain_per_1000_chars"
                | "abstract_summary_per_1000_chars"
        )
    {
        return Err(INVALID);
    }
    allowed(
        value,
        &[
            "signal",
            "operator",
            "threshold",
            "minimumMatches",
            "minimumCoreMatches",
            "minimumBuckets",
            "minimumSeparators",
            "excludeDialogue",
            "patterns",
        ],
    )?;
    for property in ["minimumCoreMatches", "minimumBuckets", "minimumSeparators"] {
        if value.get(property).is_some_and(|value| !positive(value)) {
            return Err(INVALID);
        }
    }
    let patterns = value["patterns"]
        .as_array()
        .filter(|items| (1..=METRICS).contains(&items.len()))
        .ok_or(INVALID)?;
    let mut ids = BTreeSet::new();
    let mut core = false;
    for rule in patterns {
        allowed(rule, &["id", "value", "flags", "core"])?;
        let id = nonempty(&rule["id"]).ok_or(INVALID)?;
        if !ids.insert(id)
            || !id.as_bytes()[0].is_ascii_lowercase()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || rule.get("core").is_some_and(|value| !value.is_boolean())
        {
            return Err(INVALID);
        }
        core |= rule["core"] == true;
        pattern(rule, true)?;
    }
    if signal == "reasoning_chain_per_1000_chars"
        && (!core || !positive(&value["minimumCoreMatches"]) || !positive(&value["minimumBuckets"]))
        || signal == "action_list_verbs_per_paragraph" && !positive(&value["minimumSeparators"])
    {
        return Err(INVALID);
    }
    Ok(patterns.len())
}

fn pattern(value: &Value, nonempty_match: bool) -> Result<(), &'static str> {
    let source = nonempty(&value["value"])
        .filter(|value| value.encode_utf16().count() <= 2_048)
        .ok_or(INVALID)?;
    let flags = value
        .get("flags")
        .map_or(Ok(""), |value| value.as_str().ok_or(INVALID))?;
    let mut seen = BTreeSet::new();
    if !flags
        .bytes()
        .all(|flag| b"dimsuv".contains(&flag) && seen.insert(flag))
        || seen.contains(&b'u') && seen.contains(&b'v')
    {
        return Err(INVALID);
    }
    if nonempty_match {
        bounded_metric_pattern(source)?;
    }
    let flags = Flags {
        no_opt: true,
        ..Flags::from(flags)
    };
    Regex::with_flags(source, flags).map_err(|_| INVALID)?;
    if nonempty_match {
        let consuming = without_lookarounds(source)?;
        let hir = regex_syntax::ParserBuilder::new()
            .nest_limit(64)
            .build()
            .parse(&consuming)
            .map_err(|_| INVALID)?;
        if hir.properties().minimum_len().is_none_or(|len| len == 0)
            || nested_repetition(&hir, false)
        {
            return Err(INVALID);
        }
    }
    Ok(())
}

fn without_lookarounds(source: &str) -> Result<String, &'static str> {
    let bytes = source.as_bytes();
    let mut output = Vec::new();
    let mut index = 0;
    let mut in_set = false;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            output.extend_from_slice(bytes.get(index..index + 2).ok_or(INVALID)?);
            index += 2;
            continue;
        }
        let tail = &bytes[index..];
        if !in_set
            && [b"(?=".as_slice(), b"(?!", b"(?<=", b"(?<!"]
                .iter()
                .any(|head| tail.starts_with(head))
        {
            index += lookaround_end(tail)?;
            output.extend_from_slice(b"(?:)");
            continue;
        }
        match bytes[index] {
            b'[' => in_set = true,
            b']' => in_set = false,
            _ => {}
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(output).map_err(|_| INVALID)
}

fn lookaround_end(tail: &[u8]) -> Result<usize, &'static str> {
    let mut groups = 0;
    let mut escaped = false;
    let mut in_set = false;
    for (index, byte) in tail.iter().copied().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' => escaped = true,
            b'[' => in_set = true,
            b']' => in_set = false,
            b'(' if !in_set => groups += 1,
            b')' if !in_set => {
                groups -= 1;
                if groups == 0 {
                    return Ok(index + 1);
                }
            }
            _ => {}
        }
    }
    Err(INVALID)
}

fn nested_repetition(expression: &regex_syntax::hir::Hir, quantified: bool) -> bool {
    use regex_syntax::hir::HirKind;
    match expression.kind() {
        HirKind::Repetition(repetition) => {
            (quantified && repetition.max != Some(0))
                || nested_repetition(&repetition.sub, repetition.max.is_none_or(|max| max > 1))
        }
        HirKind::Capture(group) => nested_repetition(&group.sub, quantified),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => {
            parts.iter().any(|part| nested_repetition(part, quantified))
        }
        _ => false,
    }
}

fn bounded_metric_pattern(pattern: &str) -> Result<(), &'static str> {
    let mut tokens = pattern.bytes().peekable();
    let mut in_set = false;
    let mut previous = None;
    let mut choices = 1_usize;
    let mut branches = 1;
    let mut quantifiers = 0;
    while let Some(byte) = tokens.next() {
        let count = match byte {
            b'\\' => {
                let escaped = tokens.next().ok_or(INVALID)?;
                if !in_set && (escaped.is_ascii_digit() || escaped == b'k') {
                    return Err(INVALID);
                }
                1
            }
            b'[' => {
                in_set = true;
                1
            }
            b']' => {
                in_set = false;
                1
            }
            b'*' | b'+' if !in_set => return Err(INVALID),
            b'?' if !in_set && previous != Some(b'(') => 2,
            b'|' if !in_set => {
                branches += 1;
                1
            }
            b'{' if !in_set && tokens.peek().is_some_and(u8::is_ascii_digit) => {
                let bound = tokens
                    .by_ref()
                    .take_while(|byte| *byte != b'}')
                    .collect::<Vec<_>>();
                let bound = std::str::from_utf8(&bound).map_err(|_| INVALID)?;
                let upper = bound
                    .rsplit(',')
                    .next()
                    .and_then(|part| part.parse::<usize>().ok())
                    .filter(|value| *value <= 64)
                    .ok_or(INVALID)?;
                upper + 1
            }
            _ => 1,
        };
        if count > 1 {
            choices = choices.checked_mul(count).ok_or(INVALID)?;
            quantifiers += 1;
        }
        if choices > 4_096 || branches > 64 || quantifiers > 25 {
            return Err(INVALID);
        }
        previous = Some(byte);
    }
    Ok(())
}

fn check_schema(name: &str, title: &str, schema: &Value) -> Result<(), &'static str> {
    if schema["$schema"] != "https://json-schema.org/draft/2020-12/schema"
        || schema["title"] != title
        || schema["type"] != "object"
        || schema["additionalProperties"] != false
        || strings(&schema["required"]).is_none()
    {
        return Err(INVALID);
    }
    let valid = match name {
        "judge-rules" => judge_rules_schema(schema),
        "judge-result" => judge_result_schema(schema),
        "semantic-rewrite-policy" => rewrite_schema(schema),
        _ => true,
    };
    if valid { Ok(()) } else { Err(INVALID) }
}

fn required(node: &Value, keys: &[&str]) -> bool {
    strings(&node["required"]).is_some_and(|actual| actual == keys.iter().copied().collect())
}

fn object_schema(node: &Value) -> bool {
    node["type"] == "object" && node["additionalProperties"] == false
}

fn judge_rules_schema(schema: &Value) -> bool {
    let properties = &schema["properties"];
    let rules = &properties["rules"];
    let item = &rules["items"];
    let evidence = &item["properties"]["evidence"];
    required(schema, &["schema", "module", "language", "rules"])
        && properties["schema"]["const"] == "judge-rules/v1"
        && rules["type"] == "array"
        && rules["minItems"] == 1
        && object_schema(item)
        && required(
            item,
            &[
                "id", "title", "severity", "maturity", "targets", "source", "evidence",
            ],
        )
        && object_schema(evidence)
        && required(evidence, &["mode", "minCodePoints", "maxCodePoints"])
        && evidence["properties"]["mode"]["const"] == "exact-substring"
        && evidence["properties"]["maxCodePoints"]["maximum"] == 512
}

fn judge_result_schema(schema: &Value) -> bool {
    let properties = &schema["properties"];
    let findings = &properties["findings"];
    let item = &findings["items"];
    let fields = &item["properties"];
    required(schema, &["schema", "verdict", "confidence", "findings"])
        && properties["schema"]["const"] == "quality-judge-result/v1"
        && strings(&properties["verdict"]["enum"]) == Some(BTreeSet::from(["pass", "rewrite"]))
        && findings["type"] == "array"
        && object_schema(item)
        && required(
            item,
            &[
                "ruleId",
                "evidence",
                "confidence",
                "explanation",
                "rewriteInstruction",
            ],
        )
        && fields["evidence"]["maxLength"] == 240
        && fields["explanation"]["maxLength"] == 500
        && fields["rewriteInstruction"]["maxLength"] == 500
}

fn rewrite_schema(schema: &Value) -> bool {
    let properties = &schema["properties"];
    let types = &properties["targetTypes"];
    let ids = &properties["blockingRuleIds"];
    let thresholds = &properties["minimumConfidenceByRule"];
    let confidence = &thresholds["additionalProperties"];
    let scopes = &properties["modelScopes"];
    let scope = &scopes["items"];
    let fields = &scope["properties"];
    let calibration = &properties["calibration"];
    let metadata = &calibration["properties"];
    let list = |value: &Value| value["type"] == "array" && value["minItems"] == 1;
    let lower = "^[a-z0-9]+(?:-[a-z0-9]+)*$";
    let digest = "^[a-f0-9]{64}$";
    required(
        schema,
        &[
            "schema",
            "module",
            "policyVersion",
            "activation",
            "targetTypes",
            "blockingRuleIds",
            "minimumConfidenceByRule",
            "modelScopes",
            "onUnknownModel",
            "onInconclusive",
            "multiTargetAction",
            "calibration",
        ],
    ) && properties["schema"]["const"] == "quality-semantic-rewrite-policy/v1"
        && properties["module"]["const"] == "anti-ai-flavor"
        && properties["policyVersion"]["const"] == "quality-policy/v2"
        && strings(&properties["activation"]["enum"])
            == Some(BTreeSet::from(["active", "inactive"]))
        && list(types)
        && types["uniqueItems"] == true
        && strings(&types["items"]["enum"]) == Some(BTreeSet::from(["runtime.prose"]))
        && list(ids)
        && ids["uniqueItems"] == true
        && ids["items"]["type"] == "string"
        && ids["items"]["pattern"] == lower
        && thresholds["type"] == "object"
        && thresholds["minProperties"] == 1
        && thresholds["propertyNames"]["pattern"] == lower
        && confidence["type"] == "number"
        && confidence["minimum"] == 0
        && confidence["maximum"] == 1
        && properties["onUnknownModel"]["const"] == "observe"
        && properties["onInconclusive"]["const"] == "observe"
        && strings(&properties["multiTargetAction"]["enum"])
            == Some(BTreeSet::from(["inconclusive", "rewrite-with-warning"]))
        && list(scopes)
        && object_schema(scope)
        && required(scope, &["protocol", "modelFamily", "modelIds"])
        && strings(&fields["protocol"]["enum"])
            == Some(BTreeSet::from([
                "openai-chat-compatible",
                "anthropic-messages",
                "gemini-generate-content",
            ]))
        && fields["modelFamily"]["type"] == "string"
        && fields["modelFamily"]["minLength"] == 1
        && list(&fields["modelIds"])
        && fields["modelIds"]["uniqueItems"] == true
        && object_schema(calibration)
        && required(
            calibration,
            &["corpusSha256", "reportSha256", "thresholdVersion"],
        )
        && ["corpusSha256", "reportSha256"]
            .iter()
            .all(|key| metadata[*key]["type"] == "string" && metadata[*key]["pattern"] == digest)
        && metadata["thresholdVersion"]["type"] == "string"
        && metadata["thresholdVersion"]["minLength"] == 1
}

fn rewrite(policy: &Value, rules: &BTreeMap<String, bool>) -> Result<(), &'static str> {
    exact(
        policy,
        &[
            "schema",
            "module",
            "policyVersion",
            "activation",
            "targetTypes",
            "blockingRuleIds",
            "minimumConfidenceByRule",
            "modelScopes",
            "onUnknownModel",
            "onInconclusive",
            "multiTargetAction",
            "calibration",
        ],
    )?;
    let blocking = strings(&policy["blockingRuleIds"])
        .filter(|rules| !rules.is_empty())
        .ok_or(INVALID)?;
    let thresholds = policy["minimumConfidenceByRule"]
        .as_object()
        .ok_or(INVALID)?;
    if policy["schema"] != "quality-semantic-rewrite-policy/v1"
        || policy["module"] != MODULE
        || policy["policyVersion"] != "quality-policy/v2"
        || policy["activation"] != "active"
        || strings(&policy["targetTypes"]) != Some(BTreeSet::from(["runtime.prose"]))
        || policy["onUnknownModel"] != "observe"
        || policy["onInconclusive"] != "observe"
        || !matches!(
            policy["multiTargetAction"].as_str(),
            Some("inconclusive" | "rewrite-with-warning")
        )
        || thresholds.len() != blocking.len()
        || blocking.iter().any(|id| {
            rules.get(*id) != Some(&true)
                || thresholds[*id]
                    .as_f64()
                    .is_none_or(|value| !(0.0..=1.0).contains(&value))
        })
    {
        return Err(INVALID);
    }
    let mut models = BTreeSet::new();
    for scope in policy["modelScopes"]
        .as_array()
        .filter(|scopes| !scopes.is_empty())
        .ok_or(INVALID)?
    {
        exact(scope, &["protocol", "modelFamily", "modelIds"])?;
        let protocol = nonempty(&scope["protocol"]).ok_or(INVALID)?;
        if !matches!(
            protocol,
            "openai-chat-compatible" | "anthropic-messages" | "gemini-generate-content"
        ) || nonempty(&scope["modelFamily"]).is_none()
        {
            return Err(INVALID);
        }
        for id in strings(&scope["modelIds"])
            .filter(|ids| !ids.is_empty())
            .ok_or(INVALID)?
        {
            if !models.insert((protocol, id)) {
                return Err(INVALID);
            }
        }
    }
    let calibration = &policy["calibration"];
    exact(
        calibration,
        &["corpusSha256", "reportSha256", "thresholdVersion"],
    )?;
    if ["corpusSha256", "reportSha256"].iter().any(|key| {
        nonempty(&calibration[*key])
            .is_none_or(|value| !hash(value) || value.bytes().all(|byte| byte == b'0'))
    }) || nonempty(&calibration["thresholdVersion"]).is_none()
    {
        return Err(INVALID);
    }
    Ok(())
}
