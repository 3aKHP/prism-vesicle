use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    InspectError, MAX_INPUT_BYTES,
    records::{self, Scope},
};

/// A plan for the S1 single-artifact recovery fixture. The caller verifies all
/// attachment bytes before acting on it. No provider-ready history is exposed.
#[derive(Debug)]
pub struct CandidatePlan {
    pub records: Vec<Value>,
    pub source_leaf: String,
    pub target_leaf: String,
    pub source_digest: String,
    pub source_mode: u32,
    pub target_digest: String,
    pub target_mode: u32,
}

pub fn plan_candidate_recovery(input: &str, target: &str) -> Result<CandidatePlan, InspectError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(InspectError::new("session.input_too_large"));
    }
    let records = records::parse(input, Scope::CandidateRecovery)?;
    let current = records.last().expect("nonempty normalized transcript");
    let marker = &current["metadata"];
    let invalid = || InspectError::new("recovery.invalid_candidate");
    if marker["kind"] != "candidate-selection" || current["sessionId"] != "fixture" {
        return Err(invalid());
    }
    let fork = marker["forkPointUuid"].as_str().ok_or_else(invalid)?;
    let source = marker["selectedLeafUuid"].as_str().ok_or_else(invalid)?;
    if source == target {
        return Err(InspectError::new("recovery.already_active"));
    }
    let source_branch = checked_branch(&records, fork, source)?;
    let target_branch = checked_branch(&records, fork, target)?;
    if source_branch.first_content == target_branch.first_content {
        return Err(invalid());
    }
    Ok(CandidatePlan {
        source_leaf: source.into(),
        target_leaf: target.into(),
        source_digest: source_branch.digest,
        source_mode: source_branch.mode,
        target_digest: target_branch.digest,
        target_mode: target_branch.mode,
        records,
    })
}

struct CandidateBranch {
    first_content: String,
    digest: String,
    mode: u32,
}

fn checked_branch(
    records: &[Value],
    fork: &str,
    leaf: &str,
) -> Result<CandidateBranch, InspectError> {
    let invalid = || InspectError::new("recovery.invalid_candidate");
    let branch = records::branch(records, Some(leaf)).map_err(|_| invalid())?;
    let last = branch.last().ok_or_else(invalid)?;
    if last["role"] != "assistant"
        || last["metadata"].get("toolCalls").is_some()
        || branch
            .iter()
            .rfind(|record| record["role"] == "user")
            .map(|record| &record["uuid"])
            != Some(&Value::String(fork.into()))
    {
        return Err(invalid());
    }
    // In this fixture each branch has exactly one paired, successful write.
    // File bytes still come only from the independently verified backup.
    let calls: Vec<_> = branch
        .iter()
        .enumerate()
        .filter(|(_, record)| record["metadata"].get("toolCalls").is_some())
        .collect();
    let results: Vec<_> = branch
        .iter()
        .enumerate()
        .filter(|(_, record)| record["role"] == "tool")
        .collect();
    let [(call_index, caller)] = calls.as_slice() else {
        return Err(invalid());
    };
    let [(result_index, result)] = results.as_slice() else {
        return Err(invalid());
    };
    let user_index = branch
        .iter()
        .rposition(|record| record["role"] == "user")
        .ok_or_else(invalid)?;
    // This fixture's candidate root is the direct assistant child of a
    // bootstrap snapshot. Deeper system chains may be hidden by the TS
    // candidate traversal when a snapshot also has direct content children.
    if caller["role"] != "assistant"
        || *call_index != user_index + 2
        || branch[user_index + 1]["role"] != "system"
        || branch[user_index + 1]["metadata"]["kind"] != "file-history-snapshot"
        || result_index <= call_index
    {
        return Err(invalid());
    }
    let first_content = caller["uuid"].as_str().ok_or_else(invalid)?;
    let [call] = caller["metadata"]["toolCalls"]
        .as_array()
        .ok_or_else(invalid)?
        .as_slice()
    else {
        return Err(invalid());
    };
    let id = call["id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)?;
    let arguments = call["arguments"].as_str().ok_or_else(invalid)?;
    let arguments = crate::json::parse(arguments, 0).map_err(|_| invalid())?;
    let content = arguments["content"].as_str().ok_or_else(invalid)?;
    if arguments["path"] != "workspace/candidate.txt" {
        return Err(invalid());
    }
    let result = &result["metadata"];
    let file_event = &result["fileEvent"];
    if call["name"] != "write_file"
        || result["name"] != call["name"]
        || result["toolCallId"] != id
        || result["ok"] != true
        || file_event["kind"] != "file_operation"
        || file_event["bytes"].as_u64() != Some(content.len() as u64)
        || file_event["operation"] != "write"
        || file_event["path"] != "workspace/candidate.txt"
    {
        return Err(invalid());
    }
    let bundle_record = records
        .iter()
        .rev()
        .find(|record| {
            record["metadata"]["kind"] == "candidate-file-state"
                && record["metadata"]["leafUuid"] == leaf
        })
        .ok_or_else(invalid)?;
    let bundle = &bundle_record["metadata"];
    if bundle_record["parentUuid"] != leaf
        || bundle["version"] != 2
        || bundle["forkPointUuid"] != fork
    {
        return Err(invalid());
    }
    let files = bundle["files"].as_object().ok_or_else(invalid)?;
    // Every root must have known semantics. This slice has no capability to
    // import arbitrary tree entries or to silently drop a manifest file.
    let paths = [
        ("workspace", "directory"),
        ("workspace/candidate.txt", "file"),
        ("source_materials", "absent"),
        ("reports", "absent"),
        ("test_runs", "absent"),
        ("novels", "absent"),
    ];
    if files.len() != paths.len()
        || paths.iter().any(|(path, kind)| {
            files.get(*path).is_none_or(|entry| {
                entry["kind"] != *kind
                    || (*kind != "file" && !entry.get("backup").is_some_and(Value::is_null))
            })
        })
    {
        return Err(invalid());
    }
    let digest = files["workspace/candidate.txt"]["backup"]
        .as_str()
        .ok_or_else(invalid)?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        || file_event["sha256"] != digest
    {
        return Err(invalid());
    }
    let content_hash: String = Sha256::digest(content.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if digest != content_hash {
        return Err(invalid());
    }
    let mode = files["workspace/candidate.txt"]["mode"]
        .as_u64()
        .and_then(|mode| u32::try_from(mode).ok())
        .ok_or_else(invalid)?;
    // Recovery reopens the artifact to verify retries and committed state.
    if mode & !0o777 != 0o100000 || mode & 0o400 == 0 {
        return Err(invalid());
    }
    Ok(CandidateBranch {
        first_content: first_content.into(),
        digest: digest.into(),
        mode: mode & 0o777,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD_SESSION: &str = include_str!(
        "../../../tests/fixtures/migration/corpus/candidate-file-history/project/.vesicle/sessions/fixture.jsonl"
    );
    const BETA: &str = "f5cd158a-acd7-49c3-a8d2-9caa972ff67a";

    #[test]
    fn plans_restore_by_leaf_from_original_ts_manifest() {
        let plan = plan_candidate_recovery(OLD_SESSION, BETA).unwrap();
        assert_eq!(plan.source_leaf, "142a72a6-dd6a-4977-ae99-ea96aa7789e1");
        assert_eq!(plan.target_leaf, BETA);
        assert_eq!(plan.source_mode, 0o644);
        assert_eq!(plan.target_mode, 0o644);
        assert_eq!(
            plan.source_digest,
            "b6a98d9ce9a2d9149288fa3df42d377c3e42737afdcdaf714e33c0a100b51060"
        );
        assert_eq!(
            plan.target_digest,
            "f2c82decdd7181cf98945929a62598db7e6b477e11f6e0eb0ae97020eff151ad"
        );
        assert_eq!(
            crate::inspect(OLD_SESSION, None).unwrap_err().code,
            "session.unsupported_kind"
        );
    }

    #[test]
    fn refuses_two_writes_below_the_same_candidate_root() {
        let mut records: Vec<Value> = OLD_SESSION
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let fork = records
            .iter()
            .find(|record| record["role"] == "user")
            .unwrap()["uuid"]
            .clone();
        let shared_uuid = "1f990a67-50b1-4ab3-839e-fac0e9936e7b";
        let mut shared = records
            .iter()
            .find(|record| record["uuid"] == BETA)
            .unwrap()
            .clone();
        shared["uuid"] = shared_uuid.into();
        shared["parentUuid"] = fork.clone();
        let first_child = records
            .iter()
            .position(|record| record["parentUuid"] == fork)
            .unwrap();
        for child in records
            .iter_mut()
            .filter(|record| record["parentUuid"] == fork)
        {
            child["parentUuid"] = shared_uuid.into();
        }
        records.insert(first_child, shared);
        let input = records
            .into_iter()
            .map(|record| record.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            plan_candidate_recovery(&input, BETA).unwrap_err().code,
            "recovery.invalid_candidate"
        );
    }

    #[test]
    fn refuses_branch_hidden_below_another_candidates_snapshot() {
        let input = OLD_SESSION.replace(
            "\"uuid\": \"d580bff1-27ef-4adb-a89e-f5e9053d90fb\", \"parentUuid\": \"9a31a400-4bb9-4769-a090-8707855e23b1\"",
            "\"uuid\": \"d580bff1-27ef-4adb-a89e-f5e9053d90fb\", \"parentUuid\": \"ec22eecd-0dac-44e2-a018-80856c3dcf19\"",
        );
        assert_ne!(input, OLD_SESSION);
        assert_eq!(
            plan_candidate_recovery(&input, BETA).unwrap_err().code,
            "recovery.invalid_candidate"
        );
    }

    #[test]
    fn refuses_mismatched_call_and_snapshot_digest() {
        let unpaired = OLD_SESSION.replace(
            "\"toolCallId\": \"write-beta\"",
            "\"toolCallId\": \"different\"",
        );
        assert_ne!(unpaired, OLD_SESSION);
        assert_eq!(
            plan_candidate_recovery(&unpaired, BETA).unwrap_err().code,
            "recovery.invalid_candidate"
        );
        let invalid_snapshot = OLD_SESSION.replace(
            "\"backup\": \"f2c82decdd7181cf98945929a62598db7e6b477e11f6e0eb0ae97020eff151ad\"",
            "\"backup\": \"b6a98d9ce9a2d9149288fa3df42d377c3e42737afdcdaf714e33c0a100b51060\"",
        );
        assert_ne!(invalid_snapshot, OLD_SESSION);
        assert_eq!(
            plan_candidate_recovery(&invalid_snapshot, BETA)
                .unwrap_err()
                .code,
            "recovery.invalid_candidate"
        );
    }
}
