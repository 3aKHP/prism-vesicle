use std::{ffi::OsString, path::Path};

use serde_json::{Value, json};
use vesicle_checkpoints::{
    candidate_files::{
        candidate_switch_preview, restore_fork_baseline, switch_candidate_file_state,
    },
    file_history::{FileCheckpointManager, file_checkpointing_enabled, lock_file_history},
    rewind::{
        find_rewind_point, list_rewind_points, rewind_code, rewind_code_and_conversation,
        rewind_conversation,
    },
};
use vesicle_session::{SessionError, SnapshotHead};

use crate::session::{string, usage};

pub(super) fn run(
    action: &str,
    root: &Path,
    id: &str,
    args: &[OsString],
) -> Result<Value, SessionError> {
    match (action, args) {
        ("rewind-points", flags) => Ok(json!(list_rewind_points(root, id, head(flags)?)?)),
        ("rewind", [message, flag, mode, flags @ ..]) if flag == "--mode" => {
            let mode = string(mode)?;
            if !matches!(mode, "conversation" | "code" | "both") {
                return Err(usage());
            }
            let point = find_rewind_point(root, id, head(flags)?, string(message)?)?;
            match mode {
                "conversation" => Ok(json!(rewind_conversation(root, id, &point)?)),
                "code" => Ok(json!(rewind_code(root, id, &point)?)),
                _ => Ok(json!(rewind_code_and_conversation(root, id, &point)?)),
            }
        }
        ("candidate-preview", [target]) => {
            Ok(json!(candidate_switch_preview(root, id, string(target)?)?))
        }
        ("candidate-switch", [target, flags @ ..]) => {
            let fault = match flags {
                [] => false,
                [flag] if flag == "--fault-after-first-change" => true,
                _ => return Err(usage()),
            };
            Ok(json!(switch_candidate_file_state(
                root,
                id,
                string(target)?,
                || {
                    if fault {
                        return Err(SessionError::new(
                            "checkpoint.injected_failure",
                            "Injected failure after applying the first changed path.",
                        ));
                    }
                    Ok(())
                }
            )?))
        }
        ("fork-baseline", [fork]) => Ok(json!(restore_fork_baseline(root, id, string(fork)?)?)),
        ("init-checkpoint" | "taint-checkpoint", [message]) => {
            let message = string(message)?;
            let enabled = file_checkpointing_enabled();
            if enabled {
                let _lock = lock_file_history(root)?;
                let manager = FileCheckpointManager::open(root, id, message)?;
                if action == "init-checkpoint" {
                    manager.initialize()?;
                } else {
                    manager.mark_tainted_by_host_process()?;
                }
            }
            Ok(if action == "init-checkpoint" {
                json!({"initialized": enabled})
            } else {
                json!({"tainted": enabled})
            })
        }
        _ => Err(usage()),
    }
}

fn head(flags: &[OsString]) -> Result<SnapshotHead<'_>, SessionError> {
    match flags {
        [] => Ok(SnapshotHead::Latest),
        [flag, uuid] if flag == "--head" => Ok(SnapshotHead::At(string(uuid)?)),
        _ => Err(usage()),
    }
}
