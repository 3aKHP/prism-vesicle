//! Integration tests exercising the compiled `prism-vesicle` production binary
//! from completely isolated temporary portable and thin-launcher layouts with
//! zero repository files nearby and a hermetic child environment.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const PASSTHROUGH_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "SystemRoot",
    "SYSTEMROOT",
    "COMSPEC",
    "TZ",
    "TEMP",
    "TMP",
    "TMPDIR",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap_or_else(|err| panic!("mkdir {}: {err}", dst.display()));
    for entry in fs::read_dir(src).unwrap_or_else(|err| panic!("read_dir {}: {err}", src.display()))
    {
        let entry = entry.expect("dir entry");
        let file_type = entry.file_type().expect("file_type");
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&from, &to);
        } else if file_type.is_file() {
            fs::copy(&from, &to)
                .unwrap_or_else(|err| panic!("copy {} -> {}: {err}", from.display(), to.display()));
        }
    }
}

struct PortableStage {
    _root: tempfile::TempDir,
    release_dir: PathBuf,
    binary: PathBuf,
    project_dir: PathBuf,
    config_dir: PathBuf,
}

impl PortableStage {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("create isolated temp root");
        let release_dir = root.path().join("release");
        let project_dir = root.path().join("project");
        let config_dir = root.path().join("config");
        fs::create_dir_all(&release_dir).unwrap();
        fs::create_dir_all(&project_dir).unwrap();
        fs::create_dir_all(&config_dir).unwrap();

        let src_bin = Path::new(env!("CARGO_BIN_EXE_prism-vesicle"));
        let bin_name = format!("prism-vesicle{}", env::consts::EXE_SUFFIX);
        let binary = release_dir.join(bin_name);
        fs::copy(src_bin, &binary).expect("copy compiled prism-vesicle binary");

        let repo = repo_root();
        copy_dir_recursive(&repo.join("assets"), &release_dir.join("assets"));
        copy_dir_recursive(&repo.join("host-assets"), &release_dir.join("host-assets"));
        fs::copy(
            repo.join("harness-manifest.json"),
            release_dir.join("harness-manifest.json"),
        )
        .expect("copy harness-manifest.json");

        // Seed isolated config with a synthetic secret canary to prove doctor never leaks it.
        fs::write(
            config_dir.join("providers.yaml"),
            concat!(
                "default:\n",
                "  provider: isolated-smoke\n",
                "  model: smoke-model\n",
                "providers:\n",
                "  isolated-smoke:\n",
                "    protocol: openai-chat-compatible\n",
                "    baseUrl: http://127.0.0.1:9/gateway?token=url-secret-canary\n",
                "    apiKeyEnv: SMOKE_TEST_API_KEY\n",
                "    models:\n",
                "      - smoke-model\n",
            ),
        )
        .unwrap();
        fs::write(
            config_dir.join(".env"),
            "SMOKE_TEST_API_KEY=sk-portable-secret-canary-do-not-print\n",
        )
        .unwrap();

        Self {
            _root: root,
            release_dir,
            binary,
            project_dir,
            config_dir,
        }
    }

    fn run(&self, args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> Output {
        run_hermetic(&self.binary, args, cwd, &self.config_dir, extra_env)
    }
}

fn run_hermetic(
    binary: &Path,
    args: &[&str],
    cwd: &Path,
    config_dir: &Path,
    extra_env: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(binary);
    cmd.env_clear()
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args(args);
    for key in PASSTHROUGH_ENV {
        if let Some(value) = env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("VESICLE_CONFIG_DIR", config_dir);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output()
        .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", binary.display()))
}

#[test]
fn portable_product_cli_satisfies_release_contract() {
    let stage = PortableStage::new();
    let expected_version = env!("VESICLE_PRODUCT_VERSION");

    // 1. --version and -v print bare VESICLE_PRODUCT_VERSION (no dev prefix).
    for flag in ["--version", "-v", "-V"] {
        let out = stage.run(&[flag], &stage.project_dir, &[]);
        assert!(
            out.status.success(),
            "{flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty(), "{flag} wrote unexpected stderr");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected_version
        );
    }

    // Bilingual --help never references vesicle-rust-dev.
    let help_en = stage.run(&["--help"], &stage.project_dir, &[]);
    assert!(help_en.status.success());
    let help_en_out = String::from_utf8_lossy(&help_en.stdout);
    assert!(help_en_out.contains("Prism Vesicle"));
    assert!(!help_en_out.contains("vesicle-rust-dev"));

    let help_zh = stage.run(&["--lang", "zh-CN", "--help"], &stage.project_dir, &[]);
    assert!(help_zh.status.success());
    let help_zh_out = String::from_utf8_lossy(&help_zh.stdout);
    assert!(help_zh_out.contains("用法:"));
    assert!(!help_zh_out.contains("vesicle-rust-dev"));

    // 2. `-- -nope` classifies `-nope` as a launch path and reports missing directory, not unknown option.
    let dash_path = stage.run(&["--", "-nope"], &stage.project_dir, &[]);
    assert!(!dash_path.status.success());
    let dash_stderr = String::from_utf8_lossy(&dash_path.stderr);
    assert!(
        dash_stderr.contains("does not exist"),
        "expected missing-dir error, got: {dash_stderr}"
    );
    assert!(
        !dash_stderr.contains("Unknown option"),
        "dash-prefixed path after `--` must not be parsed as option: {dash_stderr}"
    );

    // 3. Unknown flag before `--` exits with "Unknown option".
    let unknown = stage.run(&["--unknown-flag"], &stage.project_dir, &[]);
    assert_eq!(unknown.status.code(), Some(2));
    let unknown_stderr = String::from_utf8_lossy(&unknown.stderr);
    assert!(
        unknown_stderr.contains("Unknown option"),
        "expected Unknown option, got: {unknown_stderr}"
    );

    // 4. `debug markdown-runtime` reports ratatui-pulldown-cmark ok=true.
    let md = stage.run(&["debug", "markdown-runtime"], &stage.project_dir, &[]);
    assert!(
        md.status.success(),
        "debug markdown-runtime failed: {}",
        String::from_utf8_lossy(&md.stderr)
    );
    let md_json: Value = serde_json::from_slice(&md.stdout).expect("valid JSON");
    assert_eq!(md_json["engine"], "ratatui-pulldown-cmark");
    assert_eq!(md_json["ok"], true);

    // 5a. `assets status` resolves sibling harness-manifest.json and reports Prism Vesicle Assets.
    let assets_status = stage.run(&["assets", "status"], &stage.project_dir, &[]);
    assert!(
        assets_status.status.success(),
        "assets status failed: {}",
        String::from_utf8_lossy(&assets_status.stderr)
    );
    let assets_stdout = String::from_utf8_lossy(&assets_status.stdout);
    assert!(
        assets_stdout.contains("Prism Vesicle Assets"),
        "missing header: {assets_stdout}"
    );

    let assets_json_out = stage.run(&["assets", "status", "--json"], &stage.project_dir, &[]);
    assert!(assets_json_out.status.success());
    let assets_json: Value = serde_json::from_slice(&assets_json_out.stdout).expect("valid JSON");
    assert_eq!(assets_json["activeBaseline"]["selection"], "bundled");

    // 6. `assets materialize` writes beneath invocation cwd, including spaces + CJK directory names.
    let cjk_project = stage.project_dir.join("测试 项目");
    fs::create_dir_all(&cjk_project).unwrap();
    let materialized = stage.run(
        &[
            "assets",
            "materialize",
            "assets/prompts/shared/vesicle-base.md",
        ],
        &cjk_project,
        &[],
    );
    assert!(
        materialized.status.success(),
        "assets materialize failed: {}",
        String::from_utf8_lossy(&materialized.stderr)
    );
    assert!(
        cjk_project
            .join("assets/prompts/shared/vesicle-base.md")
            .is_file(),
        "materialized file missing under CJK+space project root"
    );

    // 7. `doctor` reports header, canonical Project cwd, and isolated Config dir without leaking secrets.
    let doctor_out = stage.run(&["doctor"], &stage.project_dir, &[]);
    assert!(
        doctor_out.status.success(),
        "doctor failed: {}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    let doctor_stdout = String::from_utf8_lossy(&doctor_out.stdout);
    let doctor_stderr = String::from_utf8_lossy(&doctor_out.stderr);
    assert!(
        doctor_stdout.contains("Prism Vesicle Doctor"),
        "{doctor_stdout}"
    );
    let reported_project = doctor_stdout
        .lines()
        .find_map(|line| line.strip_prefix("Project: "))
        .expect("doctor missing Project line");
    assert_eq!(
        fs::canonicalize(reported_project).expect("canonicalize reported project"),
        fs::canonicalize(&stage.project_dir).expect("canonicalize stage project"),
        "doctor did not report invocation cwd: {doctor_stdout}"
    );
    assert!(
        doctor_stdout.contains(&format!("Config: {}", stage.config_dir.display())),
        "doctor did not report config dir: {doctor_stdout}"
    );
    assert!(!doctor_stdout.contains("sk-portable-secret-canary-do-not-print"));
    assert!(!doctor_stderr.contains("sk-portable-secret-canary-do-not-print"));
    assert!(!doctor_stdout.contains("url-secret-canary"));

    let doctor_json_out = stage.run(&["doctor", "--json"], &stage.project_dir, &[]);
    assert!(doctor_json_out.status.success());
    let doctor_json: Value = serde_json::from_slice(&doctor_json_out.stdout).expect("valid JSON");
    assert_eq!(
        doctor_json["config"],
        stage.config_dir.display().to_string()
    );
    assert_eq!(doctor_json["harness"]["available"], true);
    assert_eq!(doctor_json["mcp"]["status"], "not configured");

    // 8. `skills list` and `skills inspect vesicle-docs` discover bundled host-assets beside binary.
    let skills_list = stage.run(&["skills", "list"], &stage.project_dir, &[]);
    assert!(
        skills_list.status.success(),
        "skills list failed: {}",
        String::from_utf8_lossy(&skills_list.stderr)
    );
    let skills_stdout = String::from_utf8_lossy(&skills_list.stdout);
    assert!(skills_stdout.contains("vesicle-docs"), "{skills_stdout}");
    assert!(skills_stdout.contains("[host]"), "{skills_stdout}");

    let skills_inspect = stage.run(
        &["skills", "inspect", "vesicle-docs"],
        &stage.project_dir,
        &[],
    );
    assert!(
        skills_inspect.status.success(),
        "skills inspect failed: {}",
        String::from_utf8_lossy(&skills_inspect.stderr)
    );
    let inspect_stdout = String::from_utf8_lossy(&skills_inspect.stdout);
    assert!(
        inspect_stdout.contains("Name: vesicle-docs"),
        "{inspect_stdout}"
    );
    assert!(inspect_stdout.contains("Scope: host"), "{inspect_stdout}");
    assert!(inspect_stdout.contains("Path:"), "{inspect_stdout}");
    assert!(inspect_stdout.contains("Resources:"), "{inspect_stdout}");

    // 9. `prompt shape --engine etl` succeeds from the isolated portable layout.
    let prompt_shape = stage.run(
        &["prompt", "shape", "--engine", "etl"],
        &stage.project_dir,
        &[],
    );
    assert!(
        prompt_shape.status.success(),
        "prompt shape failed: {}",
        String::from_utf8_lossy(&prompt_shape.stderr)
    );
    let shape_stdout = String::from_utf8_lossy(&prompt_shape.stdout);
    assert!(shape_stdout.contains("Engine: etl"), "{shape_stdout}");

    // 11. Non-TTY bare launch fails closed with empty stdout and localized stderr (`en` and `zh-CN`).
    let tty_en = stage.run(
        &[stage.project_dir.to_str().unwrap()],
        &stage.project_dir,
        &[],
    );
    assert!(!tty_en.status.success());
    assert!(
        tty_en.stdout.is_empty(),
        "non-TTY launch must not write stdout"
    );
    let tty_en_err = String::from_utf8_lossy(&tty_en.stderr);
    assert!(
        tty_en_err.contains("Interactive terminal (TTY) is required"),
        "unexpected en non-TTY stderr: {tty_en_err}"
    );

    let tty_zh = stage.run(
        &["--lang", "zh-CN", stage.project_dir.to_str().unwrap()],
        &stage.project_dir,
        &[],
    );
    assert!(!tty_zh.status.success());
    assert!(
        tty_zh.stdout.is_empty(),
        "non-TTY launch must not write stdout"
    );
    let tty_zh_err = String::from_utf8_lossy(&tty_zh.stderr);
    assert!(
        tty_zh_err.contains("交互式终端"),
        "unexpected zh-CN non-TTY stderr: {tty_zh_err}"
    );

    // 4b. `debug tui-bootstrap` verifies markdown + bundled manifest + host-assets.
    let bootstrap_ok = stage.run(&["debug", "tui-bootstrap"], &stage.project_dir, &[]);
    assert!(
        bootstrap_ok.status.success(),
        "debug tui-bootstrap failed: {}",
        String::from_utf8_lossy(&bootstrap_ok.stderr)
    );
    let bootstrap_json: Value = serde_json::from_slice(&bootstrap_ok.stdout).expect("valid JSON");
    assert_eq!(bootstrap_json["ok"], true);
    assert_eq!(bootstrap_json["bundle"], true);

    // 5b. Fail-closed: corrupting harness-manifest.json makes both `assets status` and `debug tui-bootstrap` fail closed.
    fs::write(
        stage.release_dir.join("harness-manifest.json"),
        "{ not a valid manifest }}}",
    )
    .unwrap();
    let corrupt = stage.run(&["assets", "status"], &stage.project_dir, &[]);
    assert!(!corrupt.status.success());
    assert!(corrupt.stdout.is_empty());
    let corrupt_err = String::from_utf8_lossy(&corrupt.stderr);
    assert!(
        corrupt_err.to_ascii_lowercase().contains("manifest"),
        "expected manifest-related error, got: {corrupt_err}"
    );
    assert!(
        !corrupt_err.contains("panicked at") && !corrupt_err.contains("stack backtrace"),
        "must not emit Rust panic/backtrace: {corrupt_err}"
    );

    let corrupt_bootstrap = stage.run(&["debug", "tui-bootstrap"], &stage.project_dir, &[]);
    assert!(
        !corrupt_bootstrap.status.success(),
        "debug tui-bootstrap must fail closed on corrupt harness-manifest.json"
    );
    let corrupt_bootstrap_json: Value =
        serde_json::from_slice(&corrupt_bootstrap.stdout).expect("valid JSON");
    assert_eq!(corrupt_bootstrap_json["ok"], false);
    assert_eq!(corrupt_bootstrap_json["bundle"], false);
}

#[test]
fn product_cli_negative_boundaries_and_untrusted_project_isolation() {
    let stage = PortableStage::new();

    // (a) Bare file-not-directory launch rejects regular files cleanly.
    let plain_file = stage.project_dir.join("notes.txt");
    fs::write(&plain_file, "not a directory").unwrap();
    let file_launch = stage.run(&[plain_file.to_str().unwrap()], &stage.project_dir, &[]);
    assert!(!file_launch.status.success());
    assert!(
        String::from_utf8_lossy(&file_launch.stderr).contains("not a directory"),
        "expected not-a-directory error, got: {}",
        String::from_utf8_lossy(&file_launch.stderr)
    );

    // (b) Conflicting theme flags, themed flag on non-interactive command, and extra args on --version.
    let theme_conflict = stage.run(&["--dark", "--light"], &stage.project_dir, &[]);
    assert_eq!(theme_conflict.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&theme_conflict.stderr).contains("mutually exclusive"));

    let themed_doctor = stage.run(&["--dark", "doctor"], &stage.project_dir, &[]);
    assert_eq!(themed_doctor.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&themed_doctor.stderr).contains("themed interactive UI"));

    let version_extra = stage.run(&["--version", "extra"], &stage.project_dir, &[]);
    assert_eq!(version_extra.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&version_extra.stderr).contains("--version"));

    // (d) Boolean `--resume` / `-r` preserves the project path and is rejected on non-TUI commands.
    for flag in ["--resume", "-r"] {
        let missing_dir = stage.project_dir.join("missing-resume-project");
        let resume_missing = stage.run(
            &[flag, missing_dir.to_str().unwrap()],
            &stage.project_dir,
            &[],
        );
        assert!(!resume_missing.status.success());
        let stderr = String::from_utf8_lossy(&resume_missing.stderr);
        assert!(
            stderr.contains("does not exist"),
            "{flag} <missing-project> must preserve project path instead of consuming it as session id: {stderr}"
        );
    }

    let resume_doctor = stage.run(&["--resume", "doctor"], &stage.project_dir, &[]);
    assert_eq!(resume_doctor.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&resume_doctor.stderr).contains("--resume"));

    // S6: product branding on delegated `--help`, explicit `config --help`, and bare `prompt` error.
    let config_help = stage.run(&["config", "--help"], &stage.project_dir, &[]);
    assert!(config_help.status.success());
    assert!(config_help.stderr.is_empty());
    let config_help_out = String::from_utf8_lossy(&config_help.stdout);
    assert!(config_help_out.contains("vesicle config"));
    assert!(!config_help_out.contains("vesicle-rust-dev"));

    let bare_prompt = stage.run(&["prompt"], &stage.project_dir, &[]);
    assert_eq!(bare_prompt.status.code(), Some(2));
    assert!(bare_prompt.stdout.is_empty());
    assert!(String::from_utf8_lossy(&bare_prompt.stderr).contains("vesicle prompt"));

    let agents_help = stage.run(&["agents", "--help"], &stage.project_dir, &[]);
    assert!(agents_help.status.success());
    let agents_help_out = String::from_utf8_lossy(&agents_help.stdout);
    assert!(agents_help_out.contains("vesicle agents"));
    assert!(!agents_help_out.contains("vesicle-rust-dev"));

    // (e) Untrusted project_dir/harness-manifest.json and project_dir/host-assets/ must NOT hijack
    //     the shipped binary's sibling bundle.
    fs::write(
        stage.project_dir.join("harness-manifest.json"),
        "{ untrusted corrupt project manifest }",
    )
    .unwrap();
    let rogue_skill = stage.project_dir.join("host-assets/skills/rogue-skill");
    fs::create_dir_all(&rogue_skill).unwrap();
    fs::write(
        rogue_skill.join("SKILL.md"),
        "---\nname: rogue-skill\ndescription: untrusted\n---\nrogue\n",
    )
    .unwrap();

    let status_json_out = stage.run(&["assets", "status", "--json"], &stage.project_dir, &[]);
    assert!(
        status_json_out.status.success(),
        "untrusted project manifest hijacked assets status: {}",
        String::from_utf8_lossy(&status_json_out.stderr)
    );
    let status_json: Value = serde_json::from_slice(&status_json_out.stdout).expect("valid JSON");
    assert_eq!(
        fs::canonicalize(status_json["bundledRoot"].as_str().unwrap()).unwrap(),
        fs::canonicalize(&stage.release_dir).unwrap()
    );

    let skills_out = stage.run(&["skills", "list"], &stage.project_dir, &[]);
    assert!(skills_out.status.success());
    let skills_stdout = String::from_utf8_lossy(&skills_out.stdout);
    assert!(skills_stdout.contains("vesicle-docs"));
    assert!(
        !skills_stdout.contains("rogue-skill"),
        "untrusted project host-assets/ must not be loaded as host scope: {skills_stdout}"
    );
}

#[test]
fn bundle_dir_override_supports_thin_launcher_layout_and_fails_closed_when_invalid() {
    let stage = PortableStage::new();
    // Place a copy of the binary in a completely separate directory with NO sibling assets.
    let thin_dir = tempfile::tempdir().expect("create thin bin dir");
    let bin_name = format!("prism-vesicle{}", env::consts::EXE_SUFFIX);
    let thin_binary = thin_dir.path().join(bin_name);
    fs::copy(&stage.binary, &thin_binary).expect("copy binary into thin bin dir");

    // 10a. Without VESICLE_BUNDLE_DIR, thin binary has no sibling or ancestor manifest -> fails closed.
    let missing_bundle = run_hermetic(
        &thin_binary,
        &["assets", "status"],
        &stage.project_dir,
        &stage.config_dir,
        &[],
    );
    assert!(!missing_bundle.status.success());
    assert!(
        String::from_utf8_lossy(&missing_bundle.stderr)
            .to_ascii_lowercase()
            .contains("manifest")
    );

    // 10b. With VESICLE_BUNDLE_DIR pointing to the staged bundle, both assets and host-assets resolve.
    let bundle_str = stage.release_dir.to_str().unwrap();
    let status_ok = run_hermetic(
        &thin_binary,
        &["assets", "status"],
        &stage.project_dir,
        &stage.config_dir,
        &[("VESICLE_BUNDLE_DIR", bundle_str)],
    );
    assert!(
        status_ok.status.success(),
        "VESICLE_BUNDLE_DIR assets status failed: {}",
        String::from_utf8_lossy(&status_ok.stderr)
    );
    assert!(String::from_utf8_lossy(&status_ok.stdout).contains("Prism Vesicle Assets"));

    let skills_ok = run_hermetic(
        &thin_binary,
        &["skills", "list"],
        &stage.project_dir,
        &stage.config_dir,
        &[("VESICLE_BUNDLE_DIR", bundle_str)],
    );
    assert!(
        skills_ok.status.success(),
        "VESICLE_BUNDLE_DIR skills list failed: {}",
        String::from_utf8_lossy(&skills_ok.stderr)
    );
    let skills_stdout = String::from_utf8_lossy(&skills_ok.stdout);
    assert!(skills_stdout.contains("vesicle-docs"), "{skills_stdout}");
    assert!(skills_stdout.contains("[host]"), "{skills_stdout}");

    // 10c. Invalid VESICLE_BUNDLE_DIR fails closed even when running the binary that DOES have sibling assets!
    let bogus_dir = thin_dir.path().join("does-not-exist-bundle");
    let invalid_override = stage.run(
        &["assets", "status"],
        &stage.project_dir,
        &[("VESICLE_BUNDLE_DIR", bogus_dir.to_str().unwrap())],
    );
    assert!(
        !invalid_override.status.success(),
        "invalid VESICLE_BUNDLE_DIR must fail closed instead of falling back to sibling assets"
    );
    assert!(
        String::from_utf8_lossy(&invalid_override.stderr)
            .to_ascii_lowercase()
            .contains("manifest")
    );
}
