use serde_json::{Value, json};
use vesicle_compact::{
    AutoCompactBlockedError, AutomaticCompactionOptions, AutomaticCompactionOutcome,
    BudgetCheckResult, BudgetInputs, Cancellation, CompactPhase, CompactSession, CompactionBackend,
    CompactionObservation, GenerationDefaults, ModelLimits, SkillContextLoss,
    append_compact_blocked, estimate_request_tokens, evaluate_budget_check,
    has_pending_interaction, run_automatic_compaction, run_mid_turn_compaction,
};
use vesicle_session::{SnapshotOptions, load_session_snapshot};

use crate::{
    AgentLoop, AgentLoopEvent,
    loop_runner::{Turn, error, uuid},
    types::LoopResult,
};

pub type SkillReattachFn<'a> =
    &'a mut dyn FnMut(&str, &[Value]) -> (Vec<Value>, Vec<SkillContextLoss>);

pub struct AutoCompactOptions<'a> {
    pub limits: ModelLimits,
    pub generation: Option<GenerationDefaults>,
    pub turn_max_tokens: Option<f64>,
    pub backend: CompactionBackend<'a>,
    pub cancellation: Cancellation<'a>,
    pub skill_reattach: Option<SkillReattachFn<'a>>,
}

impl AutoCompactOptions<'_> {
    fn budget(&self, estimate: f64, observation: CompactionObservation) -> BudgetInputs {
        BudgetInputs {
            config: self.limits.auto_compact,
            limits: Some(self.limits),
            generation: self.generation,
            turn_max_tokens: self.turn_max_tokens,
            observation,
            estimated_next_request_tokens: Some(estimate),
        }
    }

    pub(crate) fn request_generation(&self) -> Option<GenerationDefaults> {
        self.generation
            .map(|generation| GenerationDefaults {
                max_tokens: self.turn_max_tokens.or(generation.max_tokens),
                ..generation
            })
            .or_else(|| {
                self.turn_max_tokens.map(|max_tokens| GenerationDefaults {
                    max_tokens: Some(max_tokens),
                    ..GenerationDefaults::default()
                })
            })
    }
}

impl AgentLoop<'_> {
    pub(crate) fn pre_turn_compaction(
        &mut self,
        turn: &mut Turn,
        snapshot: &Value,
        input: &str,
    ) -> LoopResult<()> {
        if !self.compaction_enabled() || turn.head.is_none() {
            return Ok(());
        }
        if has_pending_interaction(snapshot) {
            (self.on_event)(AgentLoopEvent::CompactDeferred {
                phase: CompactPhase::PreTurn,
                reason: "a pending interaction must be resolved first",
            });
            return Ok(());
        }
        let incoming = json!({"role": "user", "content": input});
        let mut messages = snapshot["messages"]
            .as_array()
            .expect("projected messages")
            .clone();
        messages.push(incoming.clone());
        let result = self.check_compaction(
            turn,
            &messages,
            Some(&incoming),
            CompactPhase::PreTurn,
            false,
        )?;
        self.adopt_compaction(turn, result).map(|_| ())
    }

    pub(crate) fn compaction_messages(&self, turn: &Turn) -> LoopResult<Vec<Value>> {
        let mut snapshot =
            load_session_snapshot(self.options.root, &turn.id, SnapshotOptions::default())?;
        if snapshot["headUuid"].as_str() != turn.head.as_deref() {
            return Err(error(
                "session.head_changed",
                "The session head changed before the provider request.",
            ));
        }
        let Value::Array(mut messages) = snapshot["messages"].take() else {
            unreachable!("projected messages");
        };
        turn.insert_wire_notifications(&mut messages);
        Ok(messages)
    }

    pub(crate) fn check_mid_turn_compaction(
        &mut self,
        turn: &mut Turn,
        messages: &[Value],
        only_hard: bool,
    ) -> LoopResult<bool> {
        if !self.compaction_enabled() {
            return Ok(false);
        }
        let result =
            self.check_compaction(turn, messages, None, CompactPhase::MidTurn, only_hard)?;
        self.adopt_compaction(turn, result)
    }

    pub(crate) fn check_reloaded_request(
        &mut self,
        turn: &mut Turn,
        estimate: usize,
    ) -> LoopResult<()> {
        let options = self
            .auto_compact
            .as_ref()
            .expect("compaction is configured");
        let check =
            evaluate_budget_check(&options.budget(estimate as f64, turn.compaction_observation));
        (self.on_event)(AgentLoopEvent::CompactCheck {
            phase: CompactPhase::MidTurn,
            check,
        });
        if let BudgetCheckResult::HardCeiling { budget } = check {
            let blocked = AutoCompactBlockedError {
                message: "The reloaded compacted request still exceeds the hard input ceiling."
                    .into(),
                context: budget,
                input_persisted: true,
            };
            self.adopt_compaction(turn, AutomaticCompactionOutcome::HardFailed(blocked))?;
        }
        Ok(())
    }

    pub(crate) fn compaction_enabled(&self) -> bool {
        self.options.engine != "stage"
            && self
                .auto_compact
                .as_ref()
                .is_some_and(|options| options.limits.auto_compact.is_some())
    }

    fn check_compaction(
        &mut self,
        turn: &Turn,
        messages: &[Value],
        incoming: Option<&Value>,
        phase: CompactPhase,
        only_hard_ceiling: bool,
    ) -> LoopResult<AutomaticCompactionOutcome> {
        let options = self.auto_compact.as_mut().expect("configured compaction");
        let system = &turn.system.blocks;
        let system_prompt = system.join("\n\n");
        let estimate = |messages: &[Value]| {
            estimate_request_tokens(messages, Some(&system_prompt), &turn.tools) as f64
        };
        let estimate_replacement_tokens = |replacement: &[Value]| {
            if turn.wire_notifications.is_empty() && incoming.is_none() {
                return estimate(replacement);
            }
            let mut replacement = replacement.to_vec();
            turn.insert_wire_notifications(&mut replacement);
            replacement.extend(incoming.cloned());
            estimate(&replacement)
        };
        let generation = options.request_generation();
        let session = CompactSession {
            root: self.options.root,
            session_id: &turn.id,
            engine: self.options.engine,
            model: &self.options.model,
            system,
            generation,
            instructions: None,
            context_window: options.limits.context_window,
            cancellation: options.cancellation,
        };
        let budget = options.budget(estimate(messages), turn.compaction_observation);
        let (reattach, lost_skills) = if let Some(provider) = options.skill_reattach.as_deref_mut()
        {
            let snapshot =
                load_session_snapshot(self.options.root, &turn.id, SnapshotOptions::default())?;
            let records = snapshot["records"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            provider(&turn.id, records)
        } else {
            (Vec::new(), Vec::new())
        };
        let check = AutomaticCompactionOptions {
            expected_head: turn.expected_head(),
            budget,
            phase,
            only_hard_ceiling,
            reattach: &reattach,
            lost_skills: &lost_skills,
            estimate_replacement_tokens: &estimate_replacement_tokens,
        };
        let mut on_event = |event| (self.on_event)(AgentLoopEvent::from(event));
        if matches!(phase, CompactPhase::MidTurn) {
            run_mid_turn_compaction(&session, check, &mut options.backend, &mut on_event)
        } else {
            run_automatic_compaction(&session, check, &mut options.backend, &mut on_event)
        }
    }

    fn adopt_compaction(
        &mut self,
        turn: &mut Turn,
        result: AutomaticCompactionOutcome,
    ) -> LoopResult<bool> {
        match result {
            AutomaticCompactionOutcome::Compacted { checkpoint_uuid } => {
                turn.head = Some(checkpoint_uuid);
                turn.compaction_observation = CompactionObservation::default();
                Ok(true)
            }
            AutomaticCompactionOutcome::HardFailed(blocked) => {
                if blocked.input_persisted {
                    let notice = turn.record("system", "", json!({}));
                    let record = append_compact_blocked(
                        &turn.store,
                        turn.expected_head(),
                        &blocked,
                        notice["metadata"].clone(),
                    )?;
                    turn.head = Some(uuid(&record).into());
                }
                Err(blocked.into())
            }
            AutomaticCompactionOutcome::Cancelled { error: message } => {
                Err(error("compact.cancelled", message))
            }
            AutomaticCompactionOutcome::Skipped | AutomaticCompactionOutcome::SoftFailed => {
                Ok(false)
            }
        }
    }
}
