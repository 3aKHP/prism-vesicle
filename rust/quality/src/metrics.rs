use crate::types::QualityMetricSignal;

pub const DOCUMENT_METRIC_SIGNALS: [QualityMetricSignal; 6] = [
    QualityMetricSignal::MicroActionPer1000Chars,
    QualityMetricSignal::ActionListVerbsPerParagraph,
    QualityMetricSignal::ClichePer1000Chars,
    QualityMetricSignal::MetaphorMarkersPer1000Chars,
    QualityMetricSignal::ReasoningChainPer1000Chars,
    QualityMetricSignal::AbstractSummaryPer1000Chars,
];

pub const QUALITY_METRIC_SIGNALS: [QualityMetricSignal; 8] = [
    QualityMetricSignal::EmDashPer100Chars,
    QualityMetricSignal::PeriodPer100Chars,
    QualityMetricSignal::MicroActionPer1000Chars,
    QualityMetricSignal::ActionListVerbsPerParagraph,
    QualityMetricSignal::ClichePer1000Chars,
    QualityMetricSignal::MetaphorMarkersPer1000Chars,
    QualityMetricSignal::ReasoningChainPer1000Chars,
    QualityMetricSignal::AbstractSummaryPer1000Chars,
];

pub fn is_document_metric_signal(signal: QualityMetricSignal) -> bool {
    DOCUMENT_METRIC_SIGNALS.contains(&signal)
}

pub fn is_quality_metric_signal(value: &str) -> bool {
    QualityMetricSignal::parse(value).is_some()
}
