use serde::{Deserialize, Serialize};
use serde_json::Value;
use vesicle_session::COMPACT_CHECKPOINT_KIND;

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoCompactLimits {
    pub enabled: Option<bool>,
    pub threshold: Option<f64>,
    pub reserve_output_tokens: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelLimits {
    pub context_window: Option<f64>,
    pub max_output_tokens: Option<f64>,
    pub auto_compact: Option<AutoCompactLimits>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GenerationDefaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BudgetInputs {
    pub config: Option<AutoCompactLimits>,
    pub limits: Option<ModelLimits>,
    pub generation: Option<GenerationDefaults>,
    pub turn_max_tokens: Option<f64>,
    #[serde(flatten)]
    pub observation: CompactionObservation,
    pub estimated_next_request_tokens: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionObservation {
    pub last_context_input_tokens: Option<f64>,
    pub last_request_observation: Option<RequestObservation>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestObservation {
    pub context_input_tokens: f64,
    pub estimated_request_tokens: f64,
}

impl CompactionObservation {
    pub fn from_history(records: &[Value]) -> Self {
        let mut result = Self::default();
        for record in records.iter().rev() {
            let metadata = &record["metadata"];
            if record["role"] == "system" && metadata["kind"] == COMPACT_CHECKPOINT_KIND {
                break;
            }
            if metadata["usage"]["contextInputTokens"]
                .as_f64()
                .is_some_and(|n| n > 0.0)
            {
                result.update(
                    metadata["usage"]["contextInputTokens"].as_f64(),
                    metadata["requestEstimateTokens"]
                        .as_f64()
                        .filter(|n| *n >= 0.0),
                );
                break;
            }
        }
        result
    }

    pub fn update(&mut self, context_input_tokens: Option<f64>, estimate: Option<f64>) {
        if let Some(context_input_tokens) = context_input_tokens.filter(|n| *n > 0.0) {
            self.last_context_input_tokens = Some(context_input_tokens);
            if let Some(estimated_request_tokens) = estimate {
                self.last_request_observation = Some(RequestObservation {
                    context_input_tokens,
                    estimated_request_tokens,
                });
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InactiveReason {
    MissingConfig,
    Disabled,
    MissingThreshold,
    InvalidThreshold,
    MissingContextWindow,
    InvalidReserve,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub enum ReserveSource {
    #[serde(rename = "explicit")]
    Explicit,
    #[serde(rename = "generation-maxTokens")]
    GenerationMaxTokens,
    #[serde(rename = "model-maxOutputTokens")]
    ModelMaxOutputTokens,
    #[serde(rename = "zero")]
    Zero,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageSource {
    Provider,
    Estimated,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum AutoCompactActivation {
    Active {
        context_window: f64,
        soft_trigger_tokens: f64,
        hard_input_ceiling_tokens: f64,
        reserve_tokens: f64,
        reserve_source: ReserveSource,
        threshold: f64,
    },
    Inactive {
        reason: InactiveReason,
    },
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum BudgetCheckResult {
    Inactive {
        reason: InactiveReason,
    },
    Degraded,
    Below {
        projected_tokens: f64,
        usage_source: UsageSource,
    },
    SoftTrigger {
        #[serde(flatten)]
        budget: TriggerBudget,
    },
    HardCeiling {
        #[serde(flatten)]
        budget: TriggerBudget,
    },
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriggerBudget {
    pub projected_tokens: f64,
    pub usage_source: UsageSource,
    pub soft_trigger_tokens: f64,
    pub hard_input_ceiling_tokens: f64,
}

#[derive(Debug, Serialize)]
pub struct ProjectedOccupancy {
    pub value: f64,
    pub source: UsageSource,
}

pub fn resolve_auto_compact_activation(inputs: &BudgetInputs) -> AutoCompactActivation {
    use InactiveReason::*;
    let inactive = |reason| AutoCompactActivation::Inactive { reason };
    let Some(config) = inputs.config else {
        return inactive(MissingConfig);
    };
    if config.enabled == Some(false) {
        return inactive(Disabled);
    }
    let Some(threshold) = config.threshold.filter(|n| !n.is_nan()) else {
        return inactive(MissingThreshold);
    };
    if !(threshold > 0.0 && threshold < 1.0) {
        return inactive(InvalidThreshold);
    }
    let limits = inputs.limits.unwrap_or_default();
    let Some(window) = limits
        .context_window
        .filter(|n| n.is_finite() && n.fract() == 0.0 && *n > 0.0)
    else {
        return inactive(MissingContextWindow);
    };
    let (reserve_tokens, reserve_source) = if let Some(tokens) = config.reserve_output_tokens {
        if tokens < 0.0 || tokens >= window {
            return inactive(InvalidReserve);
        }
        (tokens, ReserveSource::Explicit)
    } else if let Some(tokens) = inputs
        .turn_max_tokens
        .or(inputs.generation.and_then(|g| g.max_tokens))
    {
        (tokens, ReserveSource::GenerationMaxTokens)
    } else if let Some(tokens) = limits.max_output_tokens {
        (tokens, ReserveSource::ModelMaxOutputTokens)
    } else {
        (0.0, ReserveSource::Zero)
    };
    let hard = window - reserve_tokens;
    if hard <= 0.0 {
        return inactive(InvalidReserve);
    }
    AutoCompactActivation::Active {
        context_window: window,
        soft_trigger_tokens: if hard.is_nan() {
            hard
        } else {
            (window * threshold).min(hard).floor()
        },
        hard_input_ceiling_tokens: hard,
        reserve_tokens,
        reserve_source,
        threshold,
    }
}

pub fn evaluate_budget_check(inputs: &BudgetInputs) -> BudgetCheckResult {
    let (soft, hard) = match resolve_auto_compact_activation(inputs) {
        AutoCompactActivation::Inactive { reason } => {
            return BudgetCheckResult::Inactive { reason };
        }
        AutoCompactActivation::Active {
            soft_trigger_tokens,
            hard_input_ceiling_tokens,
            ..
        } => (soft_trigger_tokens, hard_input_ceiling_tokens),
    };
    let Some(ProjectedOccupancy { value, source }) = project_occupancy(inputs) else {
        return BudgetCheckResult::Degraded;
    };
    if value < soft {
        return BudgetCheckResult::Below {
            projected_tokens: value,
            usage_source: source,
        };
    }
    let budget = TriggerBudget {
        projected_tokens: value,
        usage_source: source,
        soft_trigger_tokens: soft,
        hard_input_ceiling_tokens: hard,
    };
    if value <= hard {
        BudgetCheckResult::SoftTrigger { budget }
    } else {
        BudgetCheckResult::HardCeiling { budget }
    }
}

pub fn project_occupancy(inputs: &BudgetInputs) -> Option<ProjectedOccupancy> {
    let estimate = inputs.estimated_next_request_tokens;
    let observation = inputs.observation;
    let (value, source) = if let Some(pair) = observation.last_request_observation.filter(|pair| {
        pair.context_input_tokens.is_finite()
            && pair.context_input_tokens > 0.0
            && pair.estimated_request_tokens.is_finite()
            && pair.estimated_request_tokens >= 0.0
    }) {
        let growth = estimate
            .filter(|n| n.is_finite())
            .map_or(0.0, |next| (next - pair.estimated_request_tokens).max(0.0));
        (
            pair.context_input_tokens + growth,
            if growth > 0.0 {
                UsageSource::Estimated
            } else {
                UsageSource::Provider
            },
        )
    } else {
        match (
            observation.last_context_input_tokens.filter(|n| *n > 0.0),
            estimate,
        ) {
            (Some(_), Some(estimate)) if estimate.is_nan() => (estimate, UsageSource::Provider),
            (Some(provider), Some(estimate)) if estimate > provider => {
                (estimate, UsageSource::Estimated)
            }
            (Some(provider), _) => (provider, UsageSource::Provider),
            (None, Some(estimate)) => (estimate, UsageSource::Estimated),
            (None, None) => return None,
        }
    };
    Some(ProjectedOccupancy { value, source })
}

pub fn estimate_request_tokens(
    messages: &[Value],
    system_prompt: Option<&str>,
    tools: &[impl Serialize],
) -> usize {
    let mut bytes = system_prompt.map_or(0, str::len);
    let mut overhead = 4 * (messages.len() + tools.len());
    if !tools.is_empty() {
        bytes += serde_json::to_vec(tools)
            .expect("normalized tool definitions serialize")
            .len();
    }
    for message in messages {
        bytes += message["content"].as_str().map_or(0, str::len);
        if let Some(calls) = message["toolCalls"].as_array() {
            overhead += 4 * calls.len();
            for call in calls {
                bytes += call["arguments"].as_str().map_or(0, str::len);
            }
        }
    }
    bytes.div_ceil(2) + overhead
}
