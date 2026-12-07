use serde::Serialize;
use serde_json::Value;

use crate::{
    AutoCompactActivation, BudgetInputs, ModelRef, has_pending_interaction,
    resolve_auto_compact_activation, snapshot_array,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextStatus {
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_context_input_tokens: Option<f64>,
    pub activation: AutoCompactActivation,
    pub strategy: &'static str,
    pub degraded: bool,
    pub deferred: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_usage: Option<UsageTotals>,
    pub session_usage: UsageTotals,
}

pub fn inspect_context_status(
    snapshot: &Value,
    model: &ModelRef,
    budget: &BudgetInputs,
) -> ContextStatus {
    let activation = resolve_auto_compact_activation(budget);
    let (turn_usage, session_usage) = usage_totals(snapshot);
    let last_context_input_tokens = turn_usage
        .map(|usage| usage.context_input_tokens)
        .filter(|tokens| *tokens > 0.0);
    ContextStatus {
        provider: model.provider.clone(),
        model: model.model.clone(),
        context_window: budget.limits.and_then(|limits| limits.context_window),
        last_context_input_tokens,
        activation,
        strategy: "portable-summary",
        degraded: matches!(activation, AutoCompactActivation::Active { .. })
            && last_context_input_tokens.is_none()
            && budget.estimated_next_request_tokens.is_none(),
        deferred: has_pending_interaction(snapshot),
        turn_usage,
        session_usage,
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cached_input_tokens: f64,
    pub context_input_tokens: f64,
}

fn usage_totals(snapshot: &Value) -> (Option<UsageTotals>, UsageTotals) {
    let mut full = UsageTotals::default();
    let mut parent = UsageTotals::default();
    let mut agents = UsageTotals::default();
    let mut authored = false;
    for message in snapshot_array(snapshot, "messages") {
        if message["role"] == "user"
            && !matches!(
                message["kind"].as_str(),
                Some(
                    "gate-resolution"
                        | "user-question-answer"
                        | "compact-summary"
                        | "subagent-results"
                        | "background-process-results"
                        | "engine-handoff"
                )
            )
        {
            full.add(parent.with_agents(agents));
            parent = UsageTotals::default();
            agents = UsageTotals::default();
            authored = true;
        } else if let Some(usage) = message.get("usage") {
            let totals = UsageTotals::from_usage(usage);
            if matches!(
                message["kind"].as_str(),
                Some("subagent-result" | "subagent-results")
            ) {
                agents.add(totals);
            } else {
                parent.input_tokens = latest(parent.input_tokens, totals.input_tokens);
                parent.output_tokens += totals.output_tokens;
                parent.cached_input_tokens =
                    latest(parent.cached_input_tokens, totals.cached_input_tokens);
                parent.context_input_tokens =
                    latest(parent.context_input_tokens, totals.context_input_tokens);
            }
        }
    }
    let turn = parent.with_agents(agents);
    full.add(turn);
    for usage in snapshot_array(snapshot, "auxiliaryUsage") {
        full.add(UsageTotals::from_usage(usage));
    }
    let present = authored
        && [
            turn.input_tokens,
            turn.output_tokens,
            turn.cached_input_tokens,
            turn.context_input_tokens,
        ]
        .into_iter()
        .any(|value| value > 0.0);
    (present.then_some(turn), full)
}

impl UsageTotals {
    fn from_usage(usage: &Value) -> Self {
        let input = usage["contextInputTokens"]
            .as_f64()
            .or_else(|| usage["inputTokens"].as_f64())
            .unwrap_or_default();
        Self {
            input_tokens: input,
            output_tokens: usage["outputTokens"].as_f64().unwrap_or_default(),
            cached_input_tokens: usage["cacheReadInputTokens"]
                .as_f64()
                .or_else(|| usage["cacheHitInputTokens"].as_f64())
                .unwrap_or_default(),
            context_input_tokens: input,
        }
    }

    fn add(&mut self, other: Self) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cached_input_tokens += other.cached_input_tokens;
        self.context_input_tokens = latest(self.context_input_tokens, other.context_input_tokens);
    }

    fn with_agents(mut self, agents: Self) -> Self {
        let parent_context = self.context_input_tokens;
        self.add(agents);
        self.context_input_tokens = latest(agents.context_input_tokens, parent_context);
        self
    }
}

fn latest(current: f64, next: f64) -> f64 {
    if next > 0.0 { next } else { current }
}
