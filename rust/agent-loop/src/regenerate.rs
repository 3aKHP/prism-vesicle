use serde::{Deserialize, Serialize};
use serde_json::json;
use vesicle_checkpoints::{
    candidate_files::{
        compensate_failed_regenerate_file_state, ensure_candidate_post_state_if_head,
        restore_fork_baseline_if_head,
    },
    rewind::is_selectable_user_record,
};
use vesicle_compact::CompactionObservation;
use vesicle_session::{
    SessionStore, SnapshotHead, SnapshotOptions, active_session_branch, append_candidate_selection,
    load_session_records, project_session_records, validate_candidate_leaf,
};

use crate::{
    loop_runner::{Turn, error, lock_agent_loop, records, require_no_pending, uuid},
    types::{AgentLoop, ExecutionRound, LoopResult, RunPromptResult, metadata},
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Regeneration {
    fork_point_uuid: String,
    previous_leaf: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    preserved_bundle_uuid: Option<String>,
}

impl Regeneration {
    pub(crate) fn recover(records: &[serde_json::Value]) -> LoopResult<Option<Self>> {
        for record in records.iter().rev() {
            match record["metadata"]["kind"].as_str() {
                Some("regenerate-start") => {
                    return serde_json::from_value(record["metadata"].clone())
                        .map(Some)
                        .map_err(|failure| {
                            error("loop.invalid_regeneration", failure.to_string())
                        });
                }
                Some("candidate-selection" | "regenerate-aborted") => break,
                _ if is_selectable_user_record(record) => break,
                _ => {}
            }
        }
        Ok(None)
    }
}

impl AgentLoop<'_> {
    pub fn regenerate_turn(
        &mut self,
        session_id: &str,
        user_record_uuid: &str,
    ) -> LoopResult<RunPromptResult> {
        let root = self.options.root;
        let store = SessionStore::open(root, session_id)?;
        let _lock = lock_agent_loop(root)?;
        let existing = load_session_records(root, session_id)?;
        let active = project_session_records(session_id, &existing, SnapshotOptions::default())?;
        self.require_session_identity(&active)?;
        require_no_pending(&active)?;
        let active_records = records(&active);
        let fork_index = active_records
            .iter()
            .position(|record| uuid(record) == user_record_uuid);
        let user = fork_index
            .map(|index| &active_records[index])
            .filter(|record| is_selectable_user_record(record))
            .ok_or_else(|| {
                error(
                    "loop.invalid_regenerate_target",
                    "The target must be an authored user prompt on the active branch.",
                )
            })?;
        let mut turn = self.create_turn(store, session_id, &active, false);
        turn.compaction_observation = CompactionObservation::from_history(
            &active_records[..=fork_index.expect("validated fork point")],
        );
        turn.round = Some(ExecutionRound::fresh(metadata(user, "logicalTurnId"))?);
        let previous_leaf = turn.expected_head().to_owned();
        let mut expected = previous_leaf.clone();
        let candidate = records(&active)
            .iter()
            .rev()
            .find(|record| record["role"] != "system")
            .map(uuid)
            .filter(|leaf| validate_candidate_leaf(&existing, leaf).is_ok());
        let preserved_bundle_uuid = candidate
            .map(|leaf| ensure_candidate_post_state_if_head(root, session_id, leaf, &mut expected))
            .transpose()?
            .flatten()
            .map(|bundle| bundle.bundle_uuid);
        let regeneration = Regeneration {
            fork_point_uuid: user_record_uuid.into(),
            previous_leaf,
            preserved_bundle_uuid,
        };
        let mut metadata = json!(&regeneration);
        metadata["kind"] = json!("regenerate-start");
        let marker = turn.store.append_at_parents_if_head(
            &expected,
            vec![(user_record_uuid, turn.record("system", "", metadata))],
        )?;
        turn.head = Some(uuid(&marker[0]).into());
        let result = (|| {
            if regeneration.preserved_bundle_uuid.is_some() {
                restore_fork_baseline_if_head(
                    root,
                    session_id,
                    user_record_uuid,
                    turn.expected_head(),
                )?;
            }
            turn.checkpoint = self.checkpoint(session_id, user_record_uuid)?;
            turn.checkpoint_message_id = turn
                .checkpoint
                .as_ref()
                .map(|_| user_record_uuid.to_owned());
            turn.initialize_checkpoint(root)?;
            self.run_loop(&mut turn)
        })();
        self.settle_regeneration(&turn, Some(&regeneration), result, |result| {
            matches!(result, RunPromptResult::Complete { .. })
        })
    }

    pub(crate) fn settle_regeneration<T>(
        &self,
        turn: &Turn,
        regeneration: Option<&Regeneration>,
        result: LoopResult<T>,
        completed: impl FnOnce(&T) -> bool,
    ) -> LoopResult<T> {
        let Some(regeneration) = regeneration else {
            return result;
        };
        let mut result = result.and_then(|value| {
            if completed(&value) {
                self.select_regeneration(turn, regeneration)?;
            }
            Ok(value)
        });
        if let Err(failure) = &mut result
            && !matches!(
                failure.code,
                "session.head_changed" | "session.commit_uncertain"
            )
            && let Err(rollback) = compensate_failed_regenerate_file_state(
                self.options.root,
                &turn.id,
                &regeneration.fork_point_uuid,
                &regeneration.previous_leaf,
                turn.expected_head(),
                regeneration.preserved_bundle_uuid.as_deref(),
            )
        {
            failure
                .message
                .push_str(&format!(" Regeneration rollback failed ({rollback})."));
        }
        result
    }

    fn select_regeneration(&self, turn: &Turn, regeneration: &Regeneration) -> LoopResult<()> {
        let records = load_session_records(self.options.root, &turn.id)?;
        let active = active_session_branch(&records, SnapshotHead::At(turn.expected_head()))?;
        let leaf = active
            .iter()
            .rev()
            .find(|record| record["role"] != "system")
            .map(|record| uuid(record))
            .expect("completed candidate");
        append_candidate_selection(
            &turn.store,
            &records,
            turn.expected_head(),
            &regeneration.fork_point_uuid,
            leaf,
            vec![],
        )?;
        Ok(())
    }
}
