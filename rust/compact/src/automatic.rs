use std::{fmt, time::Instant};

use serde::Serialize;
use serde_json::{Value, json};
use vesicle_session::{SessionError, SessionStore};

use crate::{
    AutomaticBudget, BudgetCheckResult, BudgetInputs, CompactPhase, CompactReason, CompactSession,
    CompactTrigger, CompactionBackend, CompactionObservation, PortableCompactionOptions,
    PortableCompactionOutcome, SkillContextLoss, TriggerBudget, evaluate_budget_check,
    project_occupancy, run_portable_compaction,
};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactLifecycle {
    pub phase: CompactPhase,
    pub trigger: CompactTrigger,
    pub reason: CompactReason,
}

#[derive(Debug)]
pub enum CompactionEvent {
    Check {
        phase: CompactPhase,
        check: BudgetCheckResult,
    },
    Started(CompactLifecycle),
    Completed {
        lifecycle: CompactLifecycle,
        completion: CompactCompletion,
    },
    Failed {
        lifecycle: CompactLifecycle,
        duration_ms: u64,
        error_message: String,
    },
    Cancelled {
        lifecycle: CompactLifecycle,
        duration_ms: u64,
    },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactCompletion {
    pub checkpoint_uuid: String,
    pub evicted_units: usize,
    pub retained_units: usize,
    pub duration_ms: u64,
    pub before_tokens: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub projected_after_tokens: Option<f64>,
    pub usage_source: crate::UsageSource,
}

#[derive(Debug)]
pub enum AutomaticCompactionOutcome {
    Skipped,
    Compacted { checkpoint_uuid: String },
    Cancelled { error: String },
    SoftFailed,
    HardFailed(AutoCompactBlockedError),
}

#[derive(Debug)]
pub struct AutoCompactBlockedError {
    pub message: String,
    pub context: TriggerBudget,
    pub input_persisted: bool,
}

impl fmt::Display for AutoCompactBlockedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let context = self.context;
        write!(
            formatter,
            "{} (projected {} tokens, usage {}; soft trigger {}, hard ceiling {}). Retry, run /compact manually, or switch to a model with a larger context window.",
            self.message,
            context.projected_tokens,
            match context.usage_source {
                crate::UsageSource::Provider => "provider",
                crate::UsageSource::Estimated => "estimated",
                crate::UsageSource::Unknown => "unknown",
            },
            context.soft_trigger_tokens,
            context.hard_input_ceiling_tokens
        )
    }
}

impl std::error::Error for AutoCompactBlockedError {}

impl From<AutoCompactBlockedError> for SessionError {
    fn from(error: AutoCompactBlockedError) -> Self {
        Self::new("loop.compact_blocked", error.to_string()).in_phase(if error.input_persisted {
            "mid-turn"
        } else {
            "pre-turn"
        })
    }
}

pub struct AutomaticCompactionOptions<'a> {
    pub expected_head: &'a str,
    pub budget: BudgetInputs,
    pub phase: CompactPhase,
    pub only_hard_ceiling: bool,
    pub reattach: &'a [Value],
    pub lost_skills: &'a [SkillContextLoss],
    pub estimate_replacement_tokens: &'a dyn Fn(&[Value]) -> f64,
}

pub fn run_automatic_compaction(
    session: &CompactSession<'_>,
    options: AutomaticCompactionOptions<'_>,
    backend: &mut CompactionBackend<'_>,
    on_event: &mut dyn FnMut(CompactionEvent),
) -> Result<AutomaticCompactionOutcome, SessionError> {
    let check = evaluate_budget_check(&options.budget);
    on_event(CompactionEvent::Check {
        phase: options.phase,
        check,
    });
    let (reason, budget) = match check {
        BudgetCheckResult::HardCeiling { budget } => (CompactReason::HardCeiling, budget),
        BudgetCheckResult::SoftTrigger { budget } if !options.only_hard_ceiling => {
            (CompactReason::SoftThreshold, budget)
        }
        _ => return Ok(AutomaticCompactionOutcome::Skipped),
    };
    let lifecycle = || CompactLifecycle {
        phase: options.phase,
        trigger: CompactTrigger::Auto,
        reason,
    };
    let started = Instant::now();
    on_event(CompactionEvent::Started(lifecycle()));
    let project = |estimate| {
        project_occupancy(&BudgetInputs {
            estimated_next_request_tokens: Some(estimate),
            observation: CompactionObservation::default(),
            ..options.budget
        })
        .map_or(estimate, |occupancy| occupancy.value)
    };
    let outcome = run_portable_compaction(
        session,
        PortableCompactionOptions {
            expected_head: Some(options.expected_head),
            trigger: CompactTrigger::Auto,
            phase: options.phase,
            reason,
            reattach: options.reattach,
            lost_skills: options.lost_skills,
            automatic_budget: Some(AutomaticBudget {
                check: budget,
                before_estimate_tokens: options.budget.estimated_next_request_tokens,
                estimate_replacement_tokens: options.estimate_replacement_tokens,
                project_replacement_tokens: &project,
            }),
        },
        backend,
    )?;
    let duration_ms = started.elapsed().as_millis() as u64;
    let message = match outcome {
        PortableCompactionOutcome::Completed(done) => {
            on_event(CompactionEvent::Completed {
                lifecycle: lifecycle(),
                completion: CompactCompletion {
                    checkpoint_uuid: done.checkpoint_uuid.clone(),
                    evicted_units: done.messages_summarized,
                    retained_units: done.retained_units,
                    duration_ms,
                    before_tokens: budget.projected_tokens,
                    projected_after_tokens: done.projected_after_tokens,
                    usage_source: budget.usage_source,
                },
            });
            return Ok(AutomaticCompactionOutcome::Compacted {
                checkpoint_uuid: done.checkpoint_uuid,
            });
        }
        PortableCompactionOutcome::Cancelled { error } => {
            on_event(CompactionEvent::Cancelled {
                lifecycle: lifecycle(),
                duration_ms,
            });
            return Ok(AutomaticCompactionOutcome::Cancelled { error });
        }
        PortableCompactionOutcome::NothingToCompact => {
            "Nothing left to compact before the next request.".into()
        }
        PortableCompactionOutcome::Failed { error } => error,
    };
    on_event(CompactionEvent::Failed {
        lifecycle: lifecycle(),
        duration_ms,
        error_message: message.clone(),
    });
    if matches!(check, BudgetCheckResult::HardCeiling { .. }) {
        Ok(AutomaticCompactionOutcome::HardFailed(
            AutoCompactBlockedError {
                message,
                context: budget,
                input_persisted: matches!(options.phase, CompactPhase::MidTurn),
            },
        ))
    } else {
        Ok(AutomaticCompactionOutcome::SoftFailed)
    }
}

pub fn run_mid_turn_compaction(
    session: &CompactSession<'_>,
    mut options: AutomaticCompactionOptions<'_>,
    backend: &mut CompactionBackend<'_>,
    on_event: &mut dyn FnMut(CompactionEvent),
) -> Result<AutomaticCompactionOutcome, SessionError> {
    options.phase = CompactPhase::MidTurn;
    run_automatic_compaction(session, options, backend, on_event)
}

pub fn append_compact_blocked(
    store: &SessionStore,
    head: &str,
    error: &AutoCompactBlockedError,
    mut metadata: Value,
) -> Result<Value, SessionError> {
    metadata["kind"] = json!("compact-blocked");
    store.append_if_head(Some(head), json!({
        "role": "system",
        "content": format!("Context budget exceeded and automatic compaction failed: {} Run /compact manually or switch to a model with a larger context window.", error.message),
        "metadata": metadata,
    }))
}
