use serde::{Deserialize, Serialize};

use crate::types::{
    PolicyActivation, QualityCandidateType, QualityFinding, QualityFindingSource,
    QualityJudgeStatus, QualitySemanticRewritePolicy,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SemanticRewritePolicyDecision {
    Observe,
    Inconclusive,
    Eligible,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct QualitySemanticRewritePolicyEvaluation {
    pub decision: SemanticRewritePolicyDecision,
    pub findings: Vec<QualityFinding>,
}

/// Pure eligibility evaluation for calibrated `quality-policy/semantic-rewrite@1`.
/// Deliberately unconnected to the Runtime rewrite state machine until held-out
/// and preservation evidence promotes the policy.
pub fn evaluate_semantic_rewrite_policy(
    policy: Option<&QualitySemanticRewritePolicy>,
    judge_status: QualityJudgeStatus,
    candidate_type: QualityCandidateType,
    protocol: Option<&str>,
    model_id: Option<&str>,
    findings: &[QualityFinding],
) -> QualitySemanticRewritePolicyEvaluation {
    let Some(policy) = policy.filter(|p| p.activation == PolicyActivation::Active) else {
        return QualitySemanticRewritePolicyEvaluation {
            decision: SemanticRewritePolicyDecision::Observe,
            findings: Vec::new(),
        };
    };
    if judge_status != QualityJudgeStatus::Valid {
        return QualitySemanticRewritePolicyEvaluation {
            decision: SemanticRewritePolicyDecision::Inconclusive,
            findings: Vec::new(),
        };
    }
    let (Some(protocol), Some(model_id)) = (protocol, model_id) else {
        return QualitySemanticRewritePolicyEvaluation {
            decision: SemanticRewritePolicyDecision::Observe,
            findings: Vec::new(),
        };
    };
    if !policy.target_types.contains(&candidate_type) {
        return QualitySemanticRewritePolicyEvaluation {
            decision: SemanticRewritePolicyDecision::Observe,
            findings: Vec::new(),
        };
    }
    let matched_scope = policy
        .model_scopes
        .iter()
        .any(|scope| scope.protocol == protocol && scope.model_ids.iter().any(|id| id == model_id));
    if !matched_scope {
        return QualitySemanticRewritePolicyEvaluation {
            decision: SemanticRewritePolicyDecision::Observe,
            findings: Vec::new(),
        };
    }
    let eligible: Vec<QualityFinding> = findings
        .iter()
        .filter(|finding| {
            finding.source == Some(QualityFindingSource::Judge)
                && policy.blocking_rule_ids.contains(&finding.rule_id)
                && finding.confidence.is_some_and(|confidence| {
                    policy
                        .minimum_confidence_by_rule
                        .get(&finding.rule_id)
                        .is_some_and(|min| confidence >= *min)
                })
        })
        .cloned()
        .collect();
    if eligible.is_empty() {
        QualitySemanticRewritePolicyEvaluation {
            decision: SemanticRewritePolicyDecision::Observe,
            findings: Vec::new(),
        }
    } else {
        QualitySemanticRewritePolicyEvaluation {
            decision: SemanticRewritePolicyDecision::Eligible,
            findings: eligible,
        }
    }
}
