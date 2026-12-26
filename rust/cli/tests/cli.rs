use std::process::Command;

// Exercise the compiled native executable: accidentally accepting an unsupported
// workflow must not look like a working Rust replacement for the TS runtime.
#[test]
fn unsupported_workflows_fail_without_success_output() {
    for args in [
        vec!["resume"],
        vec!["--help", "unexpected"],
        vec!["--version", "unexpected"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
            .args(args)
            .output()
            .expect("start native development binary");
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn help_discloses_prototype_scope() {
    for args in [vec![], vec!["--help"], vec!["-h"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
            .args(args)
            .output()
            .expect("start native development binary");
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("loop --help"));
        assert!(stdout.contains("offline provider and shell fixtures"));
        assert!(stdout.contains("--version"));
    }
}

#[test]
fn version_identifies_the_development_binary() {
    let output = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
        .arg("--version")
        .output()
        .expect("start native development binary");
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "vesicle-rust-dev 2.0.0-dev.1\n"
    );
}

#[test]
fn provider_discover_and_complete_use_user_registry_and_dotenv() {
    use std::{
        fs,
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();

    let server = thread::spawn(move || {
        for response_body in [
            r#"{"data":[{"id":"mock-model"}]}"#,
            r#"{"id":"chatcmpl-cli","choices":[{"finish_reason":"stop","message":{"content":"CLI ok"}}]}"#,
        ] {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream.write_all(reply.as_bytes()).unwrap();
        }
    });

    let config_home = tempfile::TempDir::new().unwrap();
    let app_dir = config_home.path().join("prism-vesicle");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(
        app_dir.join("providers.yaml"),
        format!(
            "default:\n  provider: local-mock\n  model: mock-model\n\nproviders:\n  local-mock:\n    protocol: openai-chat-compatible\n    baseUrl: http://127.0.0.1:{port}/v1\n    apiKeyEnv: LOCAL_MOCK_KEY\n    models:\n      - mock-model\n"
        ),
    )
    .unwrap();
    fs::write(app_dir.join(".env"), "LOCAL_MOCK_KEY=sk-cli-fixture\n").unwrap();

    let run_isolated = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"));
        for key in [
            "VESICLE_PROVIDERS_FILE",
            "VESICLE_CONFIG_DIR",
            "VESICLE_HOST_CONFIG_DIR",
            "APPDATA",
            "XDG_CONFIG_HOME",
            "VESICLE_PROVIDER_PROXY",
        ] {
            cmd.env_remove(key);
        }
        cmd.args(args)
            .env("VESICLE_CONFIG_DIR", &app_dir)
            .env("APPDATA", config_home.path())
            .env("XDG_CONFIG_HOME", config_home.path())
            .output()
            .expect("run provider subcommand")
    };

    let discover = run_isolated(&["provider", "discover", "local-mock"]);
    assert!(
        discover.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&discover.stderr)
    );
    let discover_json: serde_json::Value = serde_json::from_slice(&discover.stdout).unwrap();
    assert_eq!(discover_json["models"], serde_json::json!(["mock-model"]));

    let complete = run_isolated(&["provider", "complete", "--prompt", "ping"]);
    assert!(
        complete.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&complete.stderr)
    );
    let complete_json: serde_json::Value = serde_json::from_slice(&complete.stdout).unwrap();
    assert_eq!(complete_json["response"]["content"], "CLI ok");

    // Non-Gemini / non-builtinWebSearch model must reject --web-search explicitly.
    let rejected = run_isolated(&["provider", "complete", "--prompt", "ping", "--web-search"]);
    assert!(!rejected.status.success());
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(stderr.contains("provider.web_search_unsupported"));

    server.join().expect("server thread finished cleanly");
}

#[test]
fn provider_complete_supports_openai_responses_and_gates_web_search_by_profile() {
    use std::{
        fs,
        io::{Read, Write},
        net::TcpListener,
        thread,
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept responses request");
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let response_body = r#"{"id":"resp_cli","status":"completed","output":[{"id":"ws_1","type":"web_search_call","status":"completed","action":{"type":"search","query":"cli query"}},{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"Responses CLI ok"}]}]}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(reply.as_bytes()).unwrap();
    });

    let config_home = tempfile::TempDir::new().unwrap();
    let app_dir = config_home.path().join("prism-vesicle");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(
        app_dir.join("providers.yaml"),
        format!(
            "\
default:
  provider: openai-pub
  model: gpt-5.6

providers:
  openai-pub:
    protocol: openai-responses
    responsesProfile: openai-public
    baseUrl: http://127.0.0.1:{port}/v1
    apiKeyEnv: OPENAI_MOCK_KEY
    models:
      - id: gpt-5.6
        capabilities:
          builtinWebSearch: true
  codex-relay:
    protocol: openai-responses
    responsesProfile: codex-http-relay
    baseUrl: http://127.0.0.1:{port}/v1
    apiKeyEnv: OPENAI_MOCK_KEY
    models:
      - id: gpt-5.6
        capabilities:
          builtinWebSearch: true
"
        ),
    )
    .unwrap();
    fs::write(app_dir.join(".env"), "OPENAI_MOCK_KEY=sk-resp-cli\n").unwrap();

    let run_isolated = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"));
        for key in [
            "VESICLE_PROVIDERS_FILE",
            "VESICLE_CONFIG_DIR",
            "VESICLE_HOST_CONFIG_DIR",
            "APPDATA",
            "XDG_CONFIG_HOME",
            "VESICLE_PROVIDER_PROXY",
        ] {
            cmd.env_remove(key);
        }
        cmd.args(args)
            .env("VESICLE_CONFIG_DIR", &app_dir)
            .env("APPDATA", config_home.path())
            .env("XDG_CONFIG_HOME", config_home.path())
            .output()
            .expect("run provider subcommand")
    };

    // openai-public with builtinWebSearch: true admits --web-search and returns report.
    let ok = run_isolated(&[
        "provider",
        "complete",
        "--provider",
        "openai-pub",
        "--prompt",
        "search",
        "--web-search",
    ]);
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&ok.stdout).unwrap();
    assert_eq!(json["response"]["content"], "Responses CLI ok");
    assert_eq!(
        json["response"]["webSearch"]["queries"],
        serde_json::json!(["cli query"])
    );

    // codex-http-relay does NOT admit --web-search even if model capability is set.
    let denied = run_isolated(&[
        "provider",
        "complete",
        "--provider",
        "codex-relay",
        "--prompt",
        "search",
        "--web-search",
    ]);
    assert!(!denied.status.success());
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(stderr.contains("provider.web_search_unsupported"));

    // Engine without `web_search` in default_tools (e.g. `stage`) must reject `--web-search`
    // even when protocol, profile (`openai-public`), and model (`builtinWebSearch: true`) admit it.
    let project_dir = tempfile::TempDir::new().unwrap();
    let denied_engine = run_isolated(&[
        "provider",
        "run",
        project_dir.path().to_str().unwrap(),
        "--engine",
        "stage",
        "--provider",
        "openai-pub",
        "--prompt",
        "search",
        "--web-search",
    ]);
    assert!(!denied_engine.status.success());
    let engine_stderr = String::from_utf8_lossy(&denied_engine.stderr);
    assert!(engine_stderr.contains("provider.web_search_unsupported"));

    server.join().expect("server thread finished cleanly");
}

#[test]
fn agents_subcommand_lists_profiles_and_runs_offline_script() {
    let project = tempfile::TempDir::new().unwrap();
    let script_path = project.path().join("child-script.json");
    std::fs::write(
        &script_path,
        r#"{"rounds":[{"response":{"id":"r1","content":"scripted cli answer","toolCalls":[]}}]}"#,
    )
    .unwrap();

    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("workspace root");

    let profiles = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
        .current_dir(repo_root)
        .args(["agents", "profiles", project.path().to_str().unwrap()])
        .output()
        .expect("run agents profiles");
    assert!(
        profiles.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&profiles.stderr)
    );
    let parsed_profiles: serde_json::Value = serde_json::from_slice(&profiles.stdout).unwrap();
    let ids: Vec<&str> = parsed_profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert!(ids.contains(&"explore"));
    assert!(ids.contains(&"scene-writer"));

    let run = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
        .current_dir(repo_root)
        .args([
            "agents",
            "run",
            project.path().to_str().unwrap(),
            "--profile",
            "plan",
            "--prompt",
            "Outline the arc.",
            "--mode",
            "foreground",
            "--script",
            script_path.to_str().unwrap(),
        ])
        .output()
        .expect("run agents run");
    assert!(
        run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let parsed_run: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(parsed_run["result"]["toolResult"]["ok"], true);
    let inner: serde_json::Value = serde_json::from_str(
        parsed_run["result"]["toolResult"]["content"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inner["agent_id"], "plan-1");
    assert_eq!(inner["content"], "scripted cli answer");

    // Profile whose defaultMode is background (`explore`) awaits completion even without `--mode`.
    let bg_run = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
        .current_dir(repo_root)
        .args([
            "agents",
            "run",
            project.path().to_str().unwrap(),
            "--profile",
            "explore",
            "--prompt",
            "Inspect default background mode.",
            "--script",
            script_path.to_str().unwrap(),
        ])
        .output()
        .expect("run agents run with default background profile");
    assert!(
        bg_run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bg_run.stderr)
    );
    let parsed_bg: serde_json::Value = serde_json::from_slice(&bg_run.stdout).unwrap();
    assert_eq!(parsed_bg["result"]["terminal"]["status"], "completed");
    assert_eq!(
        parsed_bg["result"]["terminal"]["content"],
        "scripted cli answer"
    );
}

#[test]
fn debug_markdown_runtime_reports_ratatui_pulldown_cmark_self_checks() {
    let output = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"))
        .args(["debug", "markdown-runtime"])
        .output()
        .expect("run debug markdown-runtime");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["engine"], "ratatui-pulldown-cmark");
    assert_eq!(parsed["strictDoubleTilde"], true);
    assert_eq!(parsed["escape"]["ok"], true);
    assert_eq!(parsed["subscript"]["ok"], true);
    assert_eq!(parsed["rendering"]["ok"], true);
}

#[test]
fn config_set_and_unset_settings_language_preserves_comments_and_validates() {
    use std::fs;

    let config_home = tempfile::TempDir::new().unwrap();
    let app_dir = config_home.path().join("prism-vesicle");
    fs::create_dir_all(&app_dir).unwrap();
    let settings_path = app_dir.join("settings.yaml");
    fs::write(
        &settings_path,
        "# user settings note\nversion: 1\nsessionTitle: auto\n",
    )
    .unwrap();

    let run_isolated = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vesicle-rust-dev"));
        for key in [
            "VESICLE_CONFIG_DIR",
            "VESICLE_HOST_CONFIG_DIR",
            "APPDATA",
            "XDG_CONFIG_HOME",
        ] {
            cmd.env_remove(key);
        }
        cmd.args(args)
            .env("VESICLE_CONFIG_DIR", &app_dir)
            .env("APPDATA", config_home.path())
            .env("XDG_CONFIG_HOME", config_home.path())
            .output()
            .expect("run config settings mutation")
    };

    let set_ok = run_isolated(&["config", "set", "settings", "language", "zh-CN"]);
    assert!(
        set_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&set_ok.stderr)
    );
    let content = fs::read_to_string(&settings_path).unwrap();
    assert!(content.contains("# user settings note"));
    assert!(content.contains("language: zh-CN"));

    let invalid = run_isolated(&["config", "set", "settings", "language", "fr-FR"]);
    assert!(!invalid.status.success());

    let unset_ok = run_isolated(&["config", "unset", "settings", "language"]);
    assert!(
        unset_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&unset_ok.stderr)
    );
    let after_unset = fs::read_to_string(&settings_path).unwrap();
    assert!(after_unset.contains("# user settings note"));
    assert!(!after_unset.contains("language:"));
}
