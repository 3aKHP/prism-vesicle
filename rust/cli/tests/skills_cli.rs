use std::{fs, path::Path, process::Command, thread, time::Duration};

use serde_json::Value;

fn run_skills(project: &Path, config: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
        .arg("skills")
        .args(args)
        .current_dir(project)
        .env("VESICLE_CONFIG_DIR", config)
        .env("VESICLE_HOST_ASSETS_DIR", project.join("no-host"))
        .output()
        .expect("run vesicle-rust-dev skills")
}

#[test]
fn cli_skills_end_to_end_lifecycle() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    let config = tmp.path().join("config");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();

    // 1. create + validate
    let out = run_skills(
        &project,
        &config,
        &["create", "my-skill", "--scope", "project"],
    );
    assert!(
        out.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let skill_dir = project.join(".agents/skills/my-skill");
    assert!(skill_dir.join("SKILL.md").is_file());
    fs::write(skill_dir.join("references/template.md"), "# Template\n").unwrap();

    let out = run_skills(
        &project,
        &config,
        &["validate", skill_dir.to_str().unwrap()],
    );
    assert!(
        out.status.success(),
        "validate failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("OK"));

    // 2. list + inspect + disable + enable
    let out = run_skills(&project, &config, &["list"]);
    assert!(out.status.success());
    let list_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(list_stdout.contains("my-skill"));
    assert!(list_stdout.contains("[project]"));

    let out = run_skills(&project, &config, &["inspect", "my-skill"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Scope: project"));

    let out = run_skills(&project, &config, &["disable", "my-skill"]);
    assert!(out.status.success());
    let out = run_skills(&project, &config, &["list"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("(disabled)"));
    let out = run_skills(&project, &config, &["enable", "my-skill"]);
    assert!(out.status.success());

    // 3. copy-template (and reject tmp/)
    let out = run_skills(
        &project,
        &config,
        &[
            "copy-template",
            "my-skill",
            "references/template.md",
            "workspace/copied.md",
        ],
    );
    assert!(
        out.status.success(),
        "copy-template failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(project.join("workspace/copied.md")).unwrap(),
        "# Template\n"
    );

    let rejected_tmp = run_skills(
        &project,
        &config,
        &[
            "copy-template",
            "my-skill",
            "references/template.md",
            "tmp/nope.md",
        ],
    );
    assert!(!rejected_tmp.status.success());

    // 3b. doctor reports Skills inventory summary (including installed count)
    let doctor_out = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
        .arg("doctor")
        .current_dir(&project)
        .env("VESICLE_CONFIG_DIR", &config)
        .env("VESICLE_HOST_ASSETS_DIR", project.join("no-host"))
        .output()
        .expect("run vesicle-rust-dev doctor");
    assert!(
        doctor_out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor_stdout = String::from_utf8_lossy(&doctor_out.stdout);
    assert!(
        doctor_stdout.contains("Skills: ") && doctor_stdout.contains("installed"),
        "doctor missing Skills summary: {doctor_stdout}"
    );

    // 4. install -> update -> rollback -> inspect -> uninstall
    let local_src = tmp.path().join("src/ext-skill");
    fs::create_dir_all(&local_src).unwrap();
    fs::write(
        local_src.join("SKILL.md"),
        "---\nname: ext-skill\ndescription: external skill\n---\nv1\n",
    )
    .unwrap();
    let out = run_skills(&project, &config, &["install", local_src.to_str().unwrap()]);
    assert!(
        out.status.success(),
        "install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 skill(s) installed."));

    thread::sleep(Duration::from_millis(20));
    fs::write(
        local_src.join("SKILL.md"),
        "---\nname: ext-skill\ndescription: external skill\n---\nv2\n",
    )
    .unwrap();
    let out = run_skills(&project, &config, &["update", "ext-skill"]);
    assert!(
        out.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Updated ext-skill:"));

    let out = run_skills(&project, &config, &["rollback", "ext-skill"]);
    assert!(
        out.status.success(),
        "rollback failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("Rolled back ext-skill"));

    let out = run_skills(&project, &config, &["inspect", "ext-skill"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Scope: installed"));

    let out = run_skills(&project, &config, &["uninstall", "ext-skill"]);
    assert!(out.status.success());

    // 5. Draft JSON contract: validate --draft --json + publish-draft --target installed --json
    let draft = project.join("tmp/skillify/draft-cli");
    fs::create_dir_all(&draft).unwrap();
    fs::write(
        draft.join("SKILL.md"),
        "---\nname: draft-cli\ndescription: draft from cli\n---\ndraft body\n",
    )
    .unwrap();
    let out = run_skills(
        &project,
        &config,
        &["validate", "tmp/skillify/draft-cli", "--draft", "--json"],
    );
    assert!(
        out.status.success(),
        "validate draft failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let val_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val_json["schema"], "vesicle.skill-draft/v1");
    assert_eq!(val_json["ok"], true);
    assert_eq!(val_json["name"], "draft-cli");

    let out = run_skills(
        &project,
        &config,
        &[
            "publish-draft",
            "tmp/skillify/draft-cli",
            "--target",
            "installed",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "publish-draft failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let pub_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(pub_json["ok"], true);
    assert_eq!(pub_json["target"], "installed");
    assert_eq!(pub_json["draftRetained"], true);
}
