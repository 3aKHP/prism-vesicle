use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use serde_json::{Value, json};
use tempfile::tempdir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("rust/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn cli_cmd(user_cfg: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"));
    cmd.env("VESICLE_CONFIG_DIR", user_cfg);
    cmd
}

#[test]
fn quality_check_and_benchmark_cli_enforce_authorization_and_caps() {
    let dir = tempdir().unwrap();
    let user_cfg = dir.path().join("cfg");
    fs::create_dir_all(&user_cfg).unwrap();
    let repo = repo_root();

    // 1. `quality check` detects tier1 slop and reports clean text cleanly.
    let out = cli_cmd(&user_cfg)
        .args([
            "quality",
            "check",
            "--engine",
            "runtime",
            "--mode",
            "observe",
            "--text",
            "空气中弥漫着铁锈味。",
            "--project",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("run quality check");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse quality check JSON");
    assert_eq!(parsed["decision"], "observe");
    assert_eq!(parsed["event"]["findingIds"][0], "zh-f0-air-thick-with");

    // 2. `quality benchmark` refuses without `--allow-live`.
    let plan_path = dir.path().join("plan.json");
    let corpus_path = dir.path().join("corpus.jsonl");
    let output_path = dir.path().join("events.jsonl");
    let report_path = dir.path().join("report.json");
    let fixtures_path = dir.path().join("fixtures.json");

    fs::write(
        &plan_path,
        serde_json::to_string_pretty(&json!({
            "schema": "quality-judge-benchmark-plan/v1",
            "runId": "cli-pilot-1",
            "policy": {
                "repeatsPerCase": 1,
                "confidenceInterval": "wilson-95",
                "majorSlices": ["genre"],
                "minimumSliceN": 1,
                "requestCap": 2,
                "tokenCap": 100000,
                "costCapUsd": 5.0,
                "maxInputTokensPerRequest": 2000,
                "judgeTimeoutMs": 15000,
                "minimumIntervalMs": 0,
                "goNoGo": {
                    "minimumRecall": 0.9,
                    "maximumFalseRewriteRate": 0.05,
                    "minimumAgreement": 0.9,
                    "maximumInvalidRate": 0.05,
                    "maximumP95LatencyMs": 15000
                },
                "earlyStop": {
                    "minimumEvaluations": 5,
                    "invalidRate": 0.5,
                    "timeoutRate": 0.5,
                    "falseRewriteRate": 0.5
                }
            },
            "models": [{
                "providerAlias": "fixture",
                "modelId": "judge-1",
                "pricing": {
                    "inputUsdPerMillionTokens": 1.0,
                    "outputUsdPerMillionTokens": 2.0
                }
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        &corpus_path,
        format!(
            "{}\n{}\n",
            json!({
                "caseId": "c1",
                "text": "雨落在站台上。",
                "targetType": "narrative-prose",
                "genre": "noir",
                "modelFamily": "fixture",
                "lengthBucket": "short",
                "pov": "third",
                "expectedVerdict": "pass",
                "expectedRuleIds": []
            }),
            json!({
                "caseId": "c2",
                "text": "她收起伞走进大厅。",
                "targetType": "narrative-prose",
                "genre": "noir",
                "modelFamily": "fixture",
                "lengthBucket": "short",
                "pov": "third",
                "expectedVerdict": "pass",
                "expectedRuleIds": []
            }),
        ),
    )
    .unwrap();
    let pass_body = json!({
        "schema": "quality-judge-result/v1",
        "verdict": "pass",
        "confidence": 0.98,
        "findings": []
    })
    .to_string();
    fs::write(
        &fixtures_path,
        serde_json::to_string(&json!([
            { "id": "r1", "content": pass_body, "toolCalls": [] },
            { "id": "r2", "content": pass_body, "toolCalls": [] }
        ]))
        .unwrap(),
    )
    .unwrap();

    let refused = cli_cmd(&user_cfg)
        .args([
            "quality",
            "benchmark",
            "--plan",
            plan_path.to_str().unwrap(),
            "--corpus",
            corpus_path.to_str().unwrap(),
            "--output",
            output_path.to_str().unwrap(),
            "--report",
            report_path.to_str().unwrap(),
            "--fixture-responses",
            fixtures_path.to_str().unwrap(),
            "--project",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("run unauthorized benchmark");
    assert!(!refused.status.success());
    let err_json: Value = serde_json::from_slice(&refused.stderr).expect("error JSON");
    assert_eq!(
        err_json["error"],
        "quality.benchmark_authorization_required"
    );
    assert!(!output_path.exists());

    // 3. With `--allow-live`, executes bounded run and stops at requestCap=2 after 1 eval.
    let allowed = cli_cmd(&user_cfg)
        .args([
            "quality",
            "benchmark",
            "--allow-live",
            "--plan",
            plan_path.to_str().unwrap(),
            "--corpus",
            corpus_path.to_str().unwrap(),
            "--output",
            output_path.to_str().unwrap(),
            "--report",
            report_path.to_str().unwrap(),
            "--fixture-responses",
            fixtures_path.to_str().unwrap(),
            "--project",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("run authorized benchmark");
    assert!(
        allowed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    let summary: Value = serde_json::from_slice(&allowed.stdout).expect("summary JSON");
    assert_eq!(summary["evaluations"], 1);
    assert_eq!(
        summary["stoppedEarly"][0]["reason"],
        "budget reserved: request cap"
    );
    assert!(report_path.is_file());
    let report: Value = serde_json::from_str(&fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_ne!(
        report["identity"]["vesicleCommit"].as_str(),
        Some("0000000000000000000000000000000000000000")
    );

    // 4. Lexically equivalent output and report paths (via `sub/../`) are rejected as non-distinct.
    let aliased_output = dir.path().join("sub").join("..").join("report.json");
    let alias_err = cli_cmd(&user_cfg)
        .args([
            "quality",
            "benchmark",
            "--allow-live",
            "--plan",
            plan_path.to_str().unwrap(),
            "--corpus",
            corpus_path.to_str().unwrap(),
            "--output",
            aliased_output.to_str().unwrap(),
            "--report",
            report_path.to_str().unwrap(),
            "--fixture-responses",
            fixtures_path.to_str().unwrap(),
            "--project",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("run aliased path benchmark");
    assert!(!alias_err.status.success());
    let alias_json: Value = serde_json::from_slice(&alias_err.stderr).expect("error JSON");
    assert_eq!(alias_json["error"], "quality.distinct_paths_required");

    // 5. Duplicate flags are rejected.
    let dup_err = cli_cmd(&user_cfg)
        .args([
            "quality",
            "benchmark",
            "--allow-live",
            "--allow-live",
            "--plan",
            plan_path.to_str().unwrap(),
            "--corpus",
            corpus_path.to_str().unwrap(),
            "--output",
            output_path.to_str().unwrap(),
            "--report",
            report_path.to_str().unwrap(),
            "--project",
            repo.to_str().unwrap(),
        ])
        .output()
        .expect("run duplicate flag benchmark");
    assert!(!dup_err.status.success());
    let dup_json: Value = serde_json::from_slice(&dup_err.stderr).expect("error JSON");
    assert_eq!(dup_json["error"], "quality.duplicate_flag");
}

#[test]
fn stage_bootstrap_and_inspect_cli_report_frozen_inputs_and_drift() {
    let dir = tempdir().unwrap();
    let user_cfg = dir.path().join("cfg");
    fs::create_dir_all(&user_cfg).unwrap();
    let project = dir.path().join("project");
    fs::create_dir_all(project.join("workspace")).unwrap();
    fs::write(
        project.join("workspace/char.md"),
        "---\nname: Lin\n---\nSilent watcher.\n",
    )
    .unwrap();
    fs::write(
        project.join("workspace/scen.md"),
        "---\nscenario_name: Rain\n---\nRain hits glass.\n<!-- logic -->\n",
    )
    .unwrap();

    let boot = cli_cmd(&user_cfg)
        .args([
            "stage",
            "bootstrap",
            "--project",
            project.to_str().unwrap(),
            "--character",
            "workspace/char.md",
            "--scenario",
            "workspace/scen.md",
            "--session",
            "cli-stage-1",
        ])
        .output()
        .expect("run stage bootstrap");
    assert!(
        boot.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&boot.stderr)
    );
    let started: Value = serde_json::from_slice(&boot.stdout).expect("stage bootstrap JSON");
    assert_eq!(started["sessionId"], "cli-stage-1");
    assert_eq!(started["tools"], json!([]));
    assert_eq!(started["stopGates"], json!([]));

    // Mutate Module A and verify `stage inspect` reports drift while preserving invariants.
    fs::write(
        project.join("workspace/char.md"),
        "---\nname: Lin\n---\nModified watcher.\n",
    )
    .unwrap();
    let insp = cli_cmd(&user_cfg)
        .args([
            "stage",
            "inspect",
            "--project",
            project.to_str().unwrap(),
            "--session",
            "cli-stage-1",
        ])
        .output()
        .expect("run stage inspect");
    assert!(
        insp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&insp.stderr)
    );
    let inspected: Value = serde_json::from_slice(&insp.stdout).expect("stage inspect JSON");
    assert_eq!(inspected["invariantsOk"], true);
    assert_eq!(inspected["driftedSources"], json!(["workspace/char.md"]));
}
