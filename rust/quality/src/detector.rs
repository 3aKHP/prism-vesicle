use std::{collections::BTreeSet, sync::OnceLock, time::Instant};

use icu_normalizer::ComposingNormalizer;
use regress::{Flags, Regex};

use crate::{
    metrics::is_document_metric_signal,
    types::{
        DetectorStatus, QualityCandidate, QualityDetectorRule, QualityError, QualityEvaluation,
        QualityFinding, QualityFindingMetric, QualityMatcher, QualityMaturity, QualityMetric,
        QualityMetricOperator, QualityMetricPattern, QualityMetricSignal, QualityProtectedRange,
        QualityUnit, sha256_hex,
    },
};

const MAX_DOCUMENT_METRIC_MATCHES_PER_TARGET: usize = 100_000;

struct TextUnit {
    start: usize,
    end: usize,
}

struct DocumentMetricBudget {
    remaining_matches: usize,
    exhausted: bool,
}

struct BuiltInRegexes {
    html_comment: Regex,
    blockquote: Regex,
    prism_hud: Regex,
    frontmatter: Regex,
    heading: Regex,
    list_item: Regex,
    table_row: Regex,
    chapter_heading: Regex,
    paragraph: Regex,
    sentence: Regex,
    fence_prefix: Regex,
    metaphor_lookback: Regex,
}

fn regexes() -> &'static BuiltInRegexes {
    static REGEXES: OnceLock<BuiltInRegexes> = OnceLock::new();
    REGEXES.get_or_init(|| BuiltInRegexes {
        html_comment: Regex::new(r"<!--[\s\S]*?(?:-->|$)").expect("html comment regex"),
        blockquote: Regex::with_flags(r"^\s*>.*$", Flags::from("m")).expect("blockquote regex"),
        prism_hud: Regex::with_flags(
            r"^\s*\[(?:Beat|Tension|Char|Scene|Turn|!Neural Chain)(?:\]|:).*$",
            Flags::from("im"),
        )
        .expect("prism hud regex"),
        frontmatter: Regex::with_flags(r"^---\s*$[\s\S]*?^---\s*$", Flags::from("m"))
            .expect("frontmatter regex"),
        heading: Regex::with_flags(r"^\s{0,3}#{1,6}\s+.*$", Flags::from("m"))
            .expect("heading regex"),
        list_item: Regex::with_flags(r"^\s*(?:[-+*]|\d+[.)])\s+.*$", Flags::from("m"))
            .expect("list item regex"),
        table_row: Regex::with_flags(r"^\s*\|.*\|\s*$", Flags::from("m")).expect("table regex"),
        chapter_heading: Regex::with_flags(
            r"^[ \t]*第[零一二三四五六七八九十百千万\d]+章(?:\s|_|$).*$",
            Flags::from("m"),
        )
        .expect("chapter heading regex"),
        paragraph: Regex::new(r"(?:^|\n\s*\n)([\s\S]*?)(?=\n\s*\n|$)").expect("paragraph regex"),
        sentence: Regex::new(r"[^。！？!?\n]+[。！？!?]?|\n").expect("sentence regex"),
        fence_prefix: Regex::new(r"^\s*(```+|~~~+)").expect("fence prefix regex"),
        metaphor_lookback: Regex::with_flags(r"好像|像是|像|仿佛|宛如|如同|犹如", Flags::from("u"))
            .expect("metaphor lookback regex"),
    })
}

pub fn normalize_candidate(content: &str) -> String {
    let lf = content.replace("\r\n", "\n").replace('\r', "\n");
    let normalizer = ComposingNormalizer::new_nfc();
    normalizer.normalize(&lf).into_owned()
}

pub fn evaluate_quality_candidate(
    candidate: &QualityCandidate,
    rules: &[QualityDetectorRule],
) -> Result<QualityEvaluation, QualityError> {
    let started = Instant::now();
    let normalized_content = normalize_candidate(&candidate.content);
    let original_u16: Vec<u16> = normalized_content.encode_utf16().collect();
    let mut combined_ranges = built_in_protected_ranges(&original_u16);
    combined_ranges.extend(validate_protected_ranges(
        &candidate.protected_ranges,
        original_u16.len(),
    )?);
    let protected_ranges = merge_ranges(combined_ranges);
    let masked_u16 = mask_ranges(&original_u16, &protected_ranges);

    let mut doc_ranges = protected_ranges;
    doc_ranges.extend(document_metric_protected_ranges(&original_u16));
    let doc_ranges = merge_ranges(doc_ranges);
    let doc_masked_u16 = mask_ranges(&original_u16, &doc_ranges);

    let mut budget = DocumentMetricBudget {
        remaining_matches: MAX_DOCUMENT_METRIC_MATCHES_PER_TARGET,
        exhausted: false,
    };

    let mut findings = Vec::new();
    for rule in rules
        .iter()
        .filter(|rule| rule.targets.iter().any(|t| t == "narrative-prose"))
    {
        findings.extend(match_rule(
            rule,
            &original_u16,
            &masked_u16,
            &doc_masked_u16,
            &mut budget,
        ));
    }

    let unique = deduplicate_findings(findings);
    let blocking_findings = unique
        .iter()
        .filter(|finding| {
            finding.maturity == QualityMaturity::Stable
                && finding.severity == "tier1"
                && !finding
                    .metric
                    .as_ref()
                    .is_some_and(|metric| is_document_metric_signal(metric.signal))
        })
        .cloned()
        .collect();

    Ok(QualityEvaluation {
        candidate_hash: sha256_hex(normalized_content.as_bytes()),
        normalized_content,
        findings: unique,
        blocking_findings,
        detector_status: if budget.exhausted {
            DetectorStatus::BudgetExhausted
        } else {
            DetectorStatus::Complete
        },
        detector_ms: started.elapsed().as_secs_f64() * 1_000.0,
    })
}

fn match_rule(
    rule: &QualityDetectorRule,
    original: &[u16],
    masked: &[u16],
    doc_masked: &[u16],
    budget: &mut DocumentMetricBudget,
) -> Vec<QualityFinding> {
    let source = match &rule.matcher {
        QualityMatcher::Metric { metric, .. } if is_document_metric_signal(metric.signal) => {
            doc_masked
        }
        _ => masked,
    };
    let unit_kind = match &rule.matcher {
        QualityMatcher::Literal { unit, .. }
        | QualityMatcher::Regex { unit, .. }
        | QualityMatcher::Metric { unit, .. } => *unit,
    };
    let units = text_units(source, unit_kind);
    let mut findings = Vec::new();

    match &rule.matcher {
        QualityMatcher::Literal { value, .. } => {
            let needle: Vec<u16> = value.encode_utf16().collect();
            if needle.is_empty() {
                return findings;
            }
            for unit in units {
                let slice = &source[unit.start..unit.end];
                if needle.len() > slice.len() {
                    continue;
                }
                let mut offset = 0;
                while offset + needle.len() <= slice.len() {
                    if let Some(pos) = find_u16_subslice(&slice[offset..], &needle) {
                        let start = unit.start + offset + pos;
                        let end = start + needle.len();
                        findings.push(build_finding(rule, original, start, end, None));
                        offset += pos + needle.len().max(1);
                    } else {
                        break;
                    }
                }
            }
        }
        QualityMatcher::Regex { value, flags, .. } => {
            let cleaned_flags: String = flags
                .as_deref()
                .unwrap_or("")
                .chars()
                .filter(|c| *c != 'g' && *c != 'y')
                .collect();
            let Ok(regex) = Regex::with_flags(value, Flags::from(cleaned_flags.as_str())) else {
                return findings;
            };
            for unit in units {
                let slice = &source[unit.start..unit.end];
                for m in regex.find_from_utf16(slice, 0) {
                    let start = unit.start + m.start();
                    let end = start + (m.end() - m.start()).max(1);
                    findings.push(build_finding(rule, original, start, end, None));
                }
            }
        }
        QualityMatcher::Metric { metric, .. } => {
            let compiled_patterns: Vec<(&QualityMetricPattern, Regex)> = metric
                .patterns
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter_map(|pattern| {
                    let flags_str = pattern.flags.as_deref().unwrap_or("u");
                    Regex::with_flags(&pattern.value, Flags::from(flags_str))
                        .ok()
                        .map(|regex| (pattern, regex))
                })
                .collect();
            for unit in units {
                if let Some(metric_finding) = match_metric(
                    rule,
                    original,
                    source,
                    &unit,
                    metric,
                    &compiled_patterns,
                    budget,
                ) {
                    findings.push(metric_finding);
                }
            }
        }
    }
    findings
}

fn match_metric(
    rule: &QualityDetectorRule,
    original: &[u16],
    source_full: &[u16],
    unit: &TextUnit,
    metric: &QualityMetric,
    compiled_patterns: &[(&QualityMetricPattern, Regex)],
    budget: &mut DocumentMetricBudget,
) -> Option<QualityFinding> {
    if metric.signal == QualityMetricSignal::EmDashPer100Chars {
        let trimmed = trim_unit(source_full, unit);
        let slice = &source_full[trimmed.start..trimmed.end];
        let em_dash = '—' as u16;
        let local = slice.iter().position(|&c| c == em_dash)?;
        let count = slice.iter().filter(|&&c| c == em_dash).count();
        let value = (count as f64 / count_code_points(slice).max(1) as f64) * 100.0;
        if !compare_metric(value, metric.operator, metric.threshold) {
            return None;
        }
        let start = trimmed.start + local;
        return Some(build_finding(
            rule,
            original,
            start,
            start + 1,
            Some(QualityFindingMetric {
                signal: metric.signal,
                value,
                threshold: metric.threshold,
            }),
        ));
    }

    if metric.signal == QualityMetricSignal::PeriodPer100Chars {
        let trimmed = trim_unit(source_full, unit);
        let raw_slice = &source_full[trimmed.start..trimmed.end];
        let masked_storage;
        let slice = if metric.exclude_dialogue == Some(true) {
            masked_storage = metric_prose(raw_slice);
            &masked_storage[..]
        } else {
            raw_slice
        };
        let period = '。' as u16;
        let count = slice.iter().filter(|&&c| c == period).count();
        if count < metric.minimum_matches.unwrap_or(1) {
            return None;
        }
        let value = (count as f64 / count_code_points(slice).max(1) as f64) * 100.0;
        if !compare_metric(value, metric.operator, metric.threshold) {
            return None;
        }
        let local = slice.iter().position(|&c| c == period)?;
        let start = trimmed.start + local;
        return Some(build_finding(
            rule,
            original,
            start,
            start + 1,
            Some(QualityFindingMetric {
                signal: metric.signal,
                value,
                threshold: metric.threshold,
            }),
        ));
    }

    let raw_slice = &source_full[unit.start..unit.end];
    let masked_storage;
    let narrative = if metric.exclude_dialogue == Some(true) {
        masked_storage = metric_prose(raw_slice);
        &masked_storage[..]
    } else {
        raw_slice
    };

    let mut first_match: Option<(usize, usize)> = None;
    let mut match_count = 0usize;
    let mut core_matches = 0usize;
    let mut buckets = BTreeSet::new();

    'pattern_loop: for (pattern, regex) in compiled_patterns {
        if budget.exhausted {
            break;
        }
        for m in regex.find_from_utf16(narrative, 0) {
            if budget.remaining_matches == 0 {
                budget.exhausted = true;
                break 'pattern_loop;
            }
            budget.remaining_matches -= 1;
            if m.start() == m.end() {
                continue;
            }
            if should_skip_metric_match(metric.signal, pattern, narrative, m.start()) {
                continue;
            }
            let current = (m.start(), m.end());
            if first_match.is_none_or(|first| current.0 < first.0) {
                first_match = Some(current);
            }
            match_count += 1;
            buckets.insert(pattern.id.as_str());
            if pattern.core == Some(true) {
                core_matches += 1;
            }
        }
    }

    if budget.exhausted
        && matches!(
            metric.operator,
            QualityMetricOperator::Lte | QualityMetricOperator::Lt
        )
    {
        return None;
    }
    let (first_start, first_end) = first_match?;
    if match_count < metric.minimum_matches.unwrap_or(1)
        || core_matches < metric.minimum_core_matches.unwrap_or(0)
        || buckets.len() < metric.minimum_buckets.unwrap_or(0)
    {
        return None;
    }

    let value = if metric.signal == QualityMetricSignal::ActionListVerbsPerParagraph {
        let separators = narrative
            .iter()
            .filter(|&&u| {
                u == '，' as u16 || u == '、' as u16 || u == '；' as u16 || u == ';' as u16
            })
            .count();
        if separators < metric.minimum_separators.unwrap_or(1) {
            return None;
        }
        match_count as f64
    } else {
        (match_count as f64 / visible_length(narrative).max(1) as f64) * 1_000.0
    };

    if !compare_metric(value, metric.operator, metric.threshold) {
        return None;
    }

    Some(build_finding(
        rule,
        original,
        unit.start + first_start,
        unit.start + first_end,
        Some(QualityFindingMetric {
            signal: metric.signal,
            value,
            threshold: metric.threshold,
        }),
    ))
}

fn should_skip_metric_match(
    signal: QualityMetricSignal,
    pattern: &QualityMetricPattern,
    narrative: &[u16],
    index: usize,
) -> bool {
    if signal != QualityMetricSignal::MetaphorMarkersPer1000Chars
        || pattern.id != "material-like-phrase"
    {
        return false;
    }
    let window = &narrative[index.saturating_sub(8)..index];
    regexes()
        .metaphor_lookback
        .find_from_utf16(window, 0)
        .next()
        .is_some()
}

fn metric_prose(text: &[u16]) -> Vec<u16> {
    let mut chars = text.to_vec();
    let quote_pairs: [(u16, u16); 7] = [
        ('「' as u16, '」' as u16),
        ('『' as u16, '』' as u16),
        ('【' as u16, '】' as u16),
        ('“' as u16, '”' as u16),
        ('‘' as u16, '’' as u16),
        ('"' as u16, '"' as u16),
        ('\'' as u16, '\'' as u16),
    ];
    for (open, close) in quote_pairs {
        let mut cursor = 0;
        while cursor < text.len() {
            let Some(rel_start) = text[cursor..].iter().position(|&u| u == open) else {
                break;
            };
            let start = cursor + rel_start;
            let Some(rel_end) = text[start + 1..].iter().position(|&u| u == close) else {
                break;
            };
            let end = start + 1 + rel_end;
            for ch in &mut chars[start..=end] {
                if *ch != '\n' as u16 {
                    *ch = ' ' as u16;
                }
            }
            cursor = end + 1;
        }
    }
    chars
}

/// Counts characters matching JS `/[一-鿿Ａ-ｚA-Za-z0-9]/gu`.
fn visible_length(units: &[u16]) -> usize {
    units
        .iter()
        .filter(|&&u| {
            (0x4E00..=0x9FFF).contains(&u)
                || (0xFF21..=0xFF5A).contains(&u)
                || (0x0041..=0x005A).contains(&u)
                || (0x0061..=0x007A).contains(&u)
                || (0x0030..=0x0039).contains(&u)
        })
        .count()
}

/// Counts Unicode scalar values (matching JS `[...str].length`).
fn count_code_points(units: &[u16]) -> usize {
    char::decode_utf16(units.iter().copied()).count()
}

fn compare_metric(value: f64, operator: QualityMetricOperator, threshold: f64) -> bool {
    match operator {
        QualityMetricOperator::Gte => value >= threshold,
        QualityMetricOperator::Gt => value > threshold,
        QualityMetricOperator::Lte => value <= threshold,
        QualityMetricOperator::Lt => value < threshold,
    }
}

fn build_finding(
    rule: &QualityDetectorRule,
    original: &[u16],
    start: usize,
    end: usize,
    metric: Option<QualityFindingMetric>,
) -> QualityFinding {
    let clamped_end = end.min(original.len());
    let clamped_start = start.min(clamped_end);
    let evidence_end = clamped_end.min(clamped_start.saturating_add(160));
    let evidence = String::from_utf16_lossy(&original[clamped_start..evidence_end]);
    QualityFinding {
        rule_id: rule.id.clone(),
        title: rule.title.clone(),
        severity: rule.severity.clone(),
        maturity: rule.maturity,
        start: clamped_start,
        end: clamped_end,
        evidence,
        source: None,
        confidence: None,
        explanation: None,
        rewrite_instruction: None,
        metric,
    }
}

fn text_units(content: &[u16], unit: QualityUnit) -> Vec<TextUnit> {
    match unit {
        QualityUnit::Candidate => vec![TextUnit {
            start: 0,
            end: content.len(),
        }],
        QualityUnit::Paragraph => regexes()
            .paragraph
            .find_from_utf16(content, 0)
            .map(|m| {
                let range = m.group(1).unwrap_or_else(|| m.range());
                TextUnit {
                    start: range.start,
                    end: range.end,
                }
            })
            .collect(),
        QualityUnit::Sentence => regexes()
            .sentence
            .find_from_utf16(content, 0)
            .map(|m| TextUnit {
                start: m.start(),
                end: m.end(),
            })
            .collect(),
    }
}

fn trim_unit(content: &[u16], unit: &TextUnit) -> TextUnit {
    let slice = &content[unit.start..unit.end];
    let leading = slice.iter().take_while(|&&u| is_js_whitespace(u)).count();
    let trailing = slice[leading..]
        .iter()
        .rev()
        .take_while(|&&u| is_js_whitespace(u))
        .count();
    let start = unit.start + leading;
    let end = (unit.end - trailing).max(start);
    TextUnit { start, end }
}

fn is_js_whitespace(u: u16) -> bool {
    matches!(
        u,
        0x0009..=0x000D
            | 0x0020
            | 0x00A0
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
            | 0xFEFF
    )
}

fn built_in_protected_ranges(content: &[u16]) -> Vec<QualityProtectedRange> {
    let r = regexes();
    let mut ranges = fenced_code_ranges(content);
    for expr in [
        &r.html_comment,
        &r.blockquote,
        &r.prism_hud,
        &r.frontmatter,
        &r.heading,
        &r.list_item,
        &r.table_row,
    ] {
        ranges.extend(regex_ranges(content, expr));
    }
    ranges
}

fn document_metric_protected_ranges(content: &[u16]) -> Vec<QualityProtectedRange> {
    regex_ranges(content, &regexes().chapter_heading)
}

fn fenced_code_ranges(content: &[u16]) -> Vec<QualityProtectedRange> {
    let mut ranges = Vec::new();
    let mut open: Option<(u16, usize)> = None;
    let mut cursor = 0;
    let fence_re = &regexes().fence_prefix;

    while cursor <= content.len() {
        let line_end = content[cursor..]
            .iter()
            .position(|&u| u == '\n' as u16)
            .map_or(content.len(), |pos| cursor + pos + 1);
        let line = &content[cursor..line_end];
        let fence_marker = fence_re
            .find_from_utf16(line, 0)
            .next()
            .and_then(|m| m.group(1))
            .and_then(|g| line.get(g.start).copied());

        if let Some((open_marker, start)) = open {
            if fence_marker == Some(open_marker) {
                ranges.push(QualityProtectedRange {
                    start,
                    end: line_end,
                });
                open = None;
            }
        } else if let Some(marker) = fence_marker {
            open = Some((marker, cursor));
        }

        if line_end == content.len() {
            break;
        }
        cursor = line_end;
    }

    if let Some((_, start)) = open {
        ranges.push(QualityProtectedRange {
            start,
            end: content.len(),
        });
    }
    ranges
}

fn regex_ranges(content: &[u16], expression: &Regex) -> Vec<QualityProtectedRange> {
    expression
        .find_from_utf16(content, 0)
        .map(|m| QualityProtectedRange {
            start: m.start(),
            end: m.end(),
        })
        .collect()
}

fn validate_protected_ranges(
    ranges: &[QualityProtectedRange],
    length: usize,
) -> Result<Vec<QualityProtectedRange>, QualityError> {
    for (index, range) in ranges.iter().enumerate() {
        if range.end <= range.start || range.end > length {
            return Err(QualityError::new(
                "quality.invalid_protected_range",
                format!(
                    "Quality protected range {} is outside the normalized candidate.",
                    index + 1
                ),
            ));
        }
    }
    Ok(ranges.to_vec())
}

fn merge_ranges(mut ranges: Vec<QualityProtectedRange>) -> Vec<QualityProtectedRange> {
    ranges.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| a.end.cmp(&b.end)));
    let mut merged: Vec<QualityProtectedRange> = Vec::new();
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
            continue;
        }
        merged.push(range);
    }
    merged
}

fn mask_ranges(content: &[u16], ranges: &[QualityProtectedRange]) -> Vec<u16> {
    let mut masked = content.to_vec();
    for range in ranges {
        let end = range.end.min(masked.len());
        let start = range.start.min(end);
        for ch in &mut masked[start..end] {
            if *ch != '\n' as u16 && *ch != '\r' as u16 {
                *ch = ' ' as u16;
            }
        }
    }
    masked
}

fn deduplicate_findings(mut findings: Vec<QualityFinding>) -> Vec<QualityFinding> {
    findings.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| a.rule_id.cmp(&b.rule_id))
    });
    let mut seen = BTreeSet::new();
    findings.retain(|f| seen.insert((f.rule_id.clone(), f.start, f.end)));
    findings
}

fn find_u16_subslice(haystack: &[u16], needle: &[u16]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
