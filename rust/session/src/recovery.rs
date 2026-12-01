use serde_json::Value;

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
    pub target_digest: String,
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
    let source_digest = checked_branch(&records, fork, source)?;
    let target_digest = checked_branch(&records, fork, target)?;
    Ok(CandidatePlan {
        source_leaf: source.into(),
        target_leaf: target.into(),
        source_digest,
        target_digest,
        records,
    })
}

fn checked_branch(records: &[Value], fork: &str, leaf: &str) -> Result<String, InspectError> {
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
        .filter_map(|record| record["metadata"].get("toolCalls"))
        .collect();
    let results: Vec<_> = branch
        .iter()
        .filter(|record| record["role"] == "tool")
        .collect();
    let [calls] = calls.as_slice() else {
        return Err(invalid());
    };
    let [result] = results.as_slice() else {
        return Err(invalid());
    };
    let [call] = calls.as_array().ok_or_else(invalid)?.as_slice() else {
        return Err(invalid());
    };
    let id = call["id"]
        .as_str()
        .filter(|value| !value.is_empty())
        .ok_or_else(invalid)?;
    let result = &result["metadata"];
    let file_event = &result["fileEvent"];
    if call["name"] != "write_file"
        || result["name"] != call["name"]
        || result["toolCallId"] != id
        || result["ok"] != true
        || file_event["operation"] != "write"
        || file_event["path"] != "workspace/candidate.txt"
    {
        return Err(invalid());
    }
    let bundle = records
        .iter()
        .rev()
        .map(|record| &record["metadata"])
        .find(|meta| meta["kind"] == "candidate-file-state" && meta["leafUuid"] == leaf)
        .ok_or_else(invalid)?;
    if bundle["version"] != 2 || bundle["forkPointUuid"] != fork {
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
        || paths
            .iter()
            .any(|(path, kind)| files.get(*path).is_none_or(|entry| entry["kind"] != *kind))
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
    Ok(digest.into())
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
