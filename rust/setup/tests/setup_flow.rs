use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use vesicle_config::{Dotenv, McpRegistry, ProviderRegistry};
use vesicle_i18n::Locale;
use vesicle_permissions::PermissionMode;
use vesicle_setup::{
    ALL_SETUP_STEPS, EnvLookup, LiveSetupEffectExecutor, McpTestOutput, ModelDiscoveryOutput,
    SetupAction, SetupConfiguration, SetupEffect, SetupEffectExecutor, SetupEffectResult,
    SetupInputState, SetupKeyOutcome, SetupMcpAuth, SetupMcpServer, SetupPermissionChoice,
    SetupProviderPreset, SetupRunOptions, SetupSession, SetupSessionStep, SetupStep,
    create_initial_setup_state, default_project_directory, handle_setup_key, handle_setup_paste,
    mask_value, normalize_openai_base_url, provider_id_from_base_url, render_setup_frame,
    resolve_project_path, resolve_setup_config_paths, set_env_values, setup_choice_items,
    setup_choice_supports_back, setup_multi_select_back_at, setup_multi_select_choices,
    setup_multi_select_value_at, setup_multi_select_visible_row_limit, setup_review_back_index,
    setup_uses_compact_height, transition_setup, write_setup_configuration,
};
use vesicle_tui::{
    terminal_title::{SETUP_TITLE, TerminalTitleConfig, TerminalTitleMode, TerminalTitleWriter},
    theme::{ThemeMode, ThemePalette},
};

#[derive(Clone, Default)]
struct RecordingTitleWriter {
    titles: Arc<Mutex<Vec<String>>>,
}

impl RecordingTitleWriter {
    fn snapshot(&self) -> Vec<String> {
        self.titles.lock().expect("lock").clone()
    }
}

impl TerminalTitleWriter for RecordingTitleWriter {
    fn set_terminal_title(&mut self, title: &str) {
        self.titles.lock().expect("lock").push(title.to_owned());
    }
}

fn tty_title_config() -> TerminalTitleConfig {
    TerminalTitleConfig {
        mode: TerminalTitleMode::Auto,
        disabled: false,
        reduced_motion: false,
        is_tty: true,
    }
}

fn map_env(pairs: &[(&str, &str)]) -> EnvLookup {
    let map: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    Arc::new(move |key| map.get(key).cloned())
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn type_text(session: &mut SetupSession<RecordingTitleWriter>, text: &str) {
    for ch in text.chars() {
        assert_eq!(
            session.apply_key(key(KeyCode::Char(ch))),
            SetupSessionStep::Continue
        );
    }
}

fn render_to_string(
    state: &vesicle_setup::SetupState,
    width: u16,
    height: u16,
    locale: Locale,
) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("test terminal");
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    terminal
        .draw(|frame| render_setup_frame(frame, state, palette, locale))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(usize::from(height));
    for y in 0..height {
        let mut row = String::with_capacity(usize::from(width));
        let mut x = 0u16;
        while x < width {
            let sym = buffer[(x, y)].symbol();
            row.push_str(sym);
            let step = vesicle_tui::format::display_width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        lines.push(row);
    }
    lines.join("\n")
}

#[test]
fn first_run_wizard_end_to_end_writes_validated_configs_and_clears_title() {
    let temp = TempDir::new().expect("tempdir");
    let config_dir = temp.path().join("config");
    let project_dir = temp.path().join("MyFirstStory");
    let env = map_env(&[("VESICLE_CONFIG_DIR", config_dir.to_str().unwrap())]);

    let writer = RecordingTitleWriter::default();
    let mut session = SetupSession::new(
        SetupRunOptions {
            initial_step: SetupStep::Welcome,
            locale: Some(Locale::En),
            theme_preference: Some(ThemeMode::Dark),
            env: Some(Arc::clone(&env)),
        },
        Some(writer.clone()),
        tty_title_config(),
    );

    assert_eq!(writer.snapshot(), vec![SETUP_TITLE]);
    assert_eq!(ALL_SETUP_STEPS.len(), 28);

    // Welcome -> ProviderProtocol -> OpenAI-compatible Chat -> BaseUrl
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::ProviderProtocol);
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::BaseUrl);

    // BaseUrl -> ApiKey -> Discovering
    type_text(&mut session, "https://api.example.com");
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::ApiKey);
    assert_eq!(session.state().base_url, "https://api.example.com/v1");

    type_text(&mut session, "provider#secret-123");
    let effect = session.apply_key(key(KeyCode::Enter));
    assert_eq!(
        effect,
        SetupSessionStep::RunEffect(SetupEffect::DiscoverModels {
            base_url: "https://api.example.com/v1".into(),
            api_key: "provider#secret-123".into(),
        })
    );
    assert_eq!(session.state().step, SetupStep::Discovering);

    // Discovery returns 2 models -> select both -> choose model-b as default
    assert_eq!(
        session.apply_effect_result(SetupEffectResult::DiscoverySucceeded(
            ModelDiscoveryOutput {
                base_url: "https://api.example.com/v1".into(),
                endpoint: "https://api.example.com/v1/models".into(),
                models: vec!["model-a".into(), "model-b".into()],
            }
        )),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::Models);
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Char(' '))),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().selected_models, vec!["model-a", "model-b"]);
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::DefaultModel);
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().default_model, "model-b");

    // TavilyChoice -> Configure Tavily -> TavilyKey
    assert_eq!(session.state().step, SetupStep::TavilyChoice);
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::TavilyKey);
    type_text(&mut session, "tvly-secret-token");
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );

    // McpChoice -> Add MCP server with CustomHeader
    assert_eq!(session.state().step, SetupStep::McpChoice);
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpName);
    type_text(&mut session, "Research Cluster");
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpUrl);
    type_text(&mut session, "https://mcp.example.com/mcp");
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpAuth);
    // Select Custom header (index 2)
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpHeader);
    // Default header is X-API-Key -> accept
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpSecret);
    type_text(&mut session, "mcp-custom-secret");
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpEngines);

    // Default engines are etl + evaluate -> Enter starts MCP test
    let mcp_effect = session.apply_key(key(KeyCode::Enter));
    assert!(matches!(
        mcp_effect,
        SetupSessionStep::RunEffect(SetupEffect::TestMcp { .. })
    ));
    assert_eq!(session.state().step, SetupStep::McpTesting);
    assert_eq!(
        session.apply_effect_result(SetupEffectResult::McpTestSucceeded(McpTestOutput {
            tool_count: 3,
            server_name: Some("Research MCP".into()),
            era: Some("modern".into()),
            protocol_version: Some("2026-07-28".into()),
        })),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpResult);
    // Save server and continue -> McpMore -> Continue -> Permissions
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::McpMore);
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::Permissions);

    // Pick INERTIA (index 1) -> ProjectChoice -> Choose folder -> Project -> Review
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::ProjectChoice);
    assert_eq!(
        session.apply_key(key(KeyCode::Down)),
        SetupSessionStep::Continue
    );
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::Project);
    assert_eq!(session.apply_key(ctrl('u')), SetupSessionStep::Continue);
    type_text(&mut session, project_dir.to_str().unwrap());
    assert_eq!(
        session.apply_key(key(KeyCode::Enter)),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::Review);

    // Trigger save -> execute real write_setup_configuration
    let save_effect = session.apply_key(key(KeyCode::Enter));
    let SetupSessionStep::RunEffect(SetupEffect::SaveConfiguration { configuration }) = save_effect
    else {
        panic!("expected SaveConfiguration effect");
    };
    assert_eq!(session.state().step, SetupStep::Saving);

    let write_result =
        write_setup_configuration(&configuration, &*env).expect("save setup configuration");
    assert_eq!(
        session.apply_effect_result(SetupEffectResult::SaveSucceeded(write_result.clone())),
        SetupSessionStep::Continue
    );
    assert_eq!(session.state().step, SetupStep::Complete);

    // Choose "Launch this folder once"
    let SetupSessionStep::Completed(completion) = session.apply_key(key(KeyCode::Enter)) else {
        panic!("expected completion");
    };
    assert!(completion.launch);
    assert_eq!(completion.project_directory, Some(project_dir.clone()));
    assert_eq!(completion.write_result, Some(write_result));
    // Terminal title was set on start and cleared upon completion.
    assert_eq!(writer.snapshot(), vec![SETUP_TITLE, ""]);

    // Verify files on disk through vesicle-config parsers.
    let provider_src = fs::read_to_string(config_dir.join("providers.yaml")).unwrap();
    let registry = ProviderRegistry::parse(&provider_src).expect("valid providers.yaml");
    assert_eq!(registry.default_provider, "example");
    assert_eq!(registry.default_model, "model-b");
    assert_eq!(
        registry.providers[0]
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["model-a", "model-b"]
    );
    assert!(!provider_src.contains("provider#secret-123"));

    let env_src = fs::read_to_string(config_dir.join(".env")).unwrap();
    let dotenv = Dotenv::parse(&env_src).expect("valid .env");
    assert_eq!(
        dotenv.file_value("EXAMPLE_API_KEY"),
        Some("provider#secret-123")
    );
    assert_eq!(
        dotenv.file_value("TAVILY_API_KEY"),
        Some("tvly-secret-token")
    );
    assert_eq!(
        dotenv.file_value("MCP_RESEARCH_CLUSTER_TOKEN"),
        Some("mcp-custom-secret")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(config_dir.join(".env"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, ".env must be owner-only 0o600 on Unix");
    }

    let mcp_src = fs::read_to_string(config_dir.join("mcp.yaml")).unwrap();
    assert!(!mcp_src.contains("mcp-custom-secret"));
    let mcp = McpRegistry::parse(&mcp_src, &dotenv).expect("valid mcp.yaml");
    assert!(mcp.enabled);
    assert_eq!(mcp.servers[0].id, "research-cluster");
    assert_eq!(
        mcp.servers[0].headers.get("X-API-Key").map(String::as_str),
        Some("mcp-custom-secret")
    );
    assert_eq!(mcp.servers[0].enabled_engines, vec!["etl", "evaluate"]);

    let permissions_src = fs::read_to_string(config_dir.join("permissions.yaml")).unwrap();
    assert!(permissions_src.contains("defaultMode: INERTIA"));
    assert!(permissions_src.contains("shellExec: false"));
    assert!(permissions_src.contains("shellInterpreter: auto"));

    // No global project pointer file is ever written.
    assert!(!config_dir.join("setup-state.json").exists());
    assert!(project_dir.is_dir());
}

#[test]
fn preserves_existing_configs_creates_backups_and_rolls_back_on_error() {
    assert_eq!(
        provider_id_from_base_url("https://api.deepseek.com/v1").unwrap(),
        "deepseek"
    );
    assert_eq!(
        provider_id_from_base_url("https://us.doro.lol/v1").unwrap(),
        "us-doro"
    );
    assert_eq!(
        set_env_values(
            "KEEP=one\nTOKEN=old\n",
            &[
                ("TOKEN".into(), "new#secret".into()),
                ("ADDED".into(), "two".into()),
            ]
        ),
        "KEEP=one\nTOKEN=\"new#secret\"\nADDED=two\n"
    );
    assert!(SetupPermissionChoice::try_from(PermissionMode::Yolo).is_err());

    let temp = TempDir::new().unwrap();
    let config_dir = temp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("providers.yaml"),
        "default:\n  provider: old\n  model: old-model\n\nproviders:\n  old:\n    protocol: openai-chat-compatible\n    baseUrl: https://old.example/v1\n    apiKeyEnv: OLD_API_KEY\n    models:\n      - old-model\n",
    )
    .unwrap();
    fs::write(
        config_dir.join(".env"),
        "OLD_API_KEY=old-secret\nKEEP_ME=yes\n",
    )
    .unwrap();
    fs::write(
        config_dir.join("permissions.yaml"),
        "version: 1\ndefaultMode: INERTIA\nshellExec: true\nshellInterpreter: git-bash\n",
    )
    .unwrap();
    fs::write(
        config_dir.join("mcp.yaml"),
        "enabled: false # intentionally disabled\n\nservers:\n",
    )
    .unwrap();

    let env = map_env(&[("VESICLE_CONFIG_DIR", config_dir.to_str().unwrap())]);
    let result = write_setup_configuration(
        &SetupConfiguration {
            provider_preset: None,
            base_url: "https://new.example/v1".into(),
            api_key: "new-secret".into(),
            model_ids: vec!["new-model".into()],
            default_model: "new-model".into(),
            tavily_api_key: None,
            mcp_servers: vec![SetupMcpServer {
                name: "public".into(),
                url: "https://mcp.example.com/mcp".into(),
                auth: SetupMcpAuth::None,
                header_name: None,
                secret: None,
                enabled_engines: vec!["etl".into()],
            }],
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: None,
        },
        &*env,
    )
    .expect("merge and backup");

    let registry =
        ProviderRegistry::parse(&fs::read_to_string(config_dir.join("providers.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        registry
            .providers
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>(),
        vec!["old", "new"]
    );
    assert_eq!(registry.default_provider, "new");
    assert_eq!(registry.default_model, "new-model");

    let env_src = fs::read_to_string(config_dir.join(".env")).unwrap();
    assert!(env_src.contains("OLD_API_KEY=old-secret"));
    assert!(env_src.contains("KEEP_ME=yes"));
    assert!(env_src.contains("NEW_API_KEY=new-secret"));

    let perm_src = fs::read_to_string(config_dir.join("permissions.yaml")).unwrap();
    assert!(perm_src.contains("defaultMode: MOMENTUM"));
    assert!(perm_src.contains("shellExec: true"));
    assert!(perm_src.contains("shellInterpreter: git-bash"));

    let dotenv = Dotenv::parse(&env_src).unwrap();
    let mcp = McpRegistry::parse(
        &fs::read_to_string(config_dir.join("mcp.yaml")).unwrap(),
        &dotenv,
    )
    .unwrap();
    assert!(mcp.enabled);
    assert_eq!(mcp.servers.len(), 1);
    assert!(
        result
            .backups
            .iter()
            .any(|p| p.to_string_lossy().contains("providers.yaml.backup-"))
    );
    assert!(
        result
            .backups
            .iter()
            .any(|p| p.to_string_lossy().contains(".env.backup-"))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let env_backup = result
            .backups
            .iter()
            .find(|p| p.to_string_lossy().contains(".env.backup-"))
            .unwrap();
        assert_eq!(
            fs::metadata(env_backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Rollback test: directory blocking permissions.yaml must leave existing files intact with no backups.
    let rb_dir = temp.path().join("rollback-config");
    fs::create_dir_all(rb_dir.join("permissions.yaml")).unwrap();
    let provider_original = "default:\n  provider: old\n  model: old-model\n\nproviders:\n  old:\n    protocol: openai-chat-compatible\n    baseUrl: https://old.example/v1\n    apiKeyEnv: OLD_API_KEY\n    models:\n      - old-model\n";
    fs::write(rb_dir.join("providers.yaml"), provider_original).unwrap();
    fs::write(rb_dir.join(".env"), "OLD_API_KEY=old-secret\n").unwrap();
    let rb_env = map_env(&[("VESICLE_CONFIG_DIR", rb_dir.to_str().unwrap())]);

    assert!(
        write_setup_configuration(
            &SetupConfiguration {
                provider_preset: None,
                base_url: "https://new.example/v1".into(),
                api_key: "new-secret".into(),
                model_ids: vec!["new-model".into()],
                default_model: "new-model".into(),
                tavily_api_key: None,
                mcp_servers: Vec::new(),
                permission_mode: SetupPermissionChoice::Momentum,
                project_directory: None,
            },
            &*rb_env,
        )
        .is_err()
    );
    assert_eq!(
        fs::read_to_string(rb_dir.join("providers.yaml")).unwrap(),
        provider_original
    );
    assert_eq!(
        fs::read_to_string(rb_dir.join(".env")).unwrap(),
        "OLD_API_KEY=old-secret\n"
    );
    let leftover_backups: Vec<_> = fs::read_dir(&rb_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".backup-"))
        .collect();
    assert!(leftover_backups.is_empty());
}

#[test]
fn preserves_recognized_responses_profile_refuses_chat_downgrade_and_allows_subset_migration() {
    let temp = TempDir::new().unwrap();
    let config_dir = temp.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("providers.yaml"),
        "default:\n  provider: relay\n  model: codex-model\n\nproviders:\n  relay:\n    protocol: openai-responses\n    baseUrl: https://relay.example/v1\n    apiKeyEnv: RELAY_API_KEY\n    authMethod: bearer\n    userAgent: legacy-agent\n    responsesProfile: codex-beta-2026-02-06\n    responsesTransport: websocket\n    models:\n      - codex-model\n",
    )
    .unwrap();
    fs::write(config_dir.join(".env"), "RELAY_API_KEY=old-secret\n").unwrap();
    let env = map_env(&[("VESICLE_CONFIG_DIR", config_dir.to_str().unwrap())]);

    // 1. No preset preserves exact profile/transport/auth/userAgent.
    write_setup_configuration(
        &SetupConfiguration {
            provider_preset: None,
            base_url: "https://relay.example/v1".into(),
            api_key: "new-secret".into(),
            model_ids: vec!["codex-model".into()],
            default_model: "codex-model".into(),
            tavily_api_key: None,
            mcp_servers: Vec::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: None,
        },
        &*env,
    )
    .unwrap();
    let reg =
        ProviderRegistry::parse(&fs::read_to_string(config_dir.join("providers.yaml")).unwrap())
            .unwrap();
    assert_eq!(reg.providers[0].protocol, "openai-responses");
    assert_eq!(reg.providers[0].auth_method.as_deref(), Some("bearer"));
    assert_eq!(reg.providers[0].user_agent.as_deref(), Some("legacy-agent"));
    assert_eq!(
        reg.providers[0].responses_profile.as_deref(),
        Some("codex-beta-2026-02-06")
    );
    assert_eq!(
        reg.providers[0].responses_transport.as_deref(),
        Some("websocket")
    );

    // 2. Coarse OpenAI Responses preset preserves the Codex WS profile too.
    write_setup_configuration(
        &SetupConfiguration {
            provider_preset: Some(SetupProviderPreset::OpenAiResponses),
            base_url: "https://relay.example/v1".into(),
            api_key: "newer-secret".into(),
            model_ids: vec!["codex-model".into()],
            default_model: "codex-model".into(),
            tavily_api_key: None,
            mcp_servers: Vec::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: None,
        },
        &*env,
    )
    .unwrap();
    let reg =
        ProviderRegistry::parse(&fs::read_to_string(config_dir.join("providers.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        reg.providers[0].responses_profile.as_deref(),
        Some("codex-beta-2026-02-06")
    );
    assert_eq!(
        reg.providers[0].responses_transport.as_deref(),
        Some("websocket")
    );

    // 3. Explicit Chat preset against recognized Responses endpoint is REFUSED.
    let err = write_setup_configuration(
        &SetupConfiguration {
            provider_preset: Some(SetupProviderPreset::ChatCompatible),
            base_url: "https://relay.example/v1".into(),
            api_key: "new-secret".into(),
            model_ids: vec!["codex-model".into()],
            default_model: "codex-model".into(),
            tavily_api_key: None,
            mcp_servers: Vec::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: None,
        },
        &*env,
    )
    .unwrap_err();
    assert!(
        err.message()
            .contains("will not replace existing Responses provider")
    );

    // 4. Explicit subset migration (MiMo) replaces profile with reviewed HTTP defaults.
    write_setup_configuration(
        &SetupConfiguration {
            provider_preset: Some(SetupProviderPreset::MimoResponses),
            base_url: "https://relay.example/v1".into(),
            api_key: "mimo-secret".into(),
            model_ids: vec!["mimo-v2.5-pro".into()],
            default_model: "mimo-v2.5-pro".into(),
            tavily_api_key: None,
            mcp_servers: Vec::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: None,
        },
        &*env,
    )
    .unwrap();
    let reg =
        ProviderRegistry::parse(&fs::read_to_string(config_dir.join("providers.yaml")).unwrap())
            .unwrap();
    assert_eq!(reg.providers[0].auth_method.as_deref(), Some("x-api-key"));
    assert_eq!(
        reg.providers[0].responses_profile.as_deref(),
        Some("mimo-subset-2026-07-30")
    );
    assert_eq!(
        reg.providers[0].responses_transport.as_deref(),
        Some("http")
    );
    assert_eq!(reg.providers[0].user_agent, None);

    // 5. DeepSeek Responses enforces supported models and writes pinned 2026-08-19 profile.
    let ds_dir = temp.path().join("deepseek-config");
    let ds_env = map_env(&[("VESICLE_CONFIG_DIR", ds_dir.to_str().unwrap())]);
    let ds_err = write_setup_configuration(
        &SetupConfiguration {
            provider_preset: Some(SetupProviderPreset::DeepSeekResponses),
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: "secret".into(),
            model_ids: vec!["deepseek-chat".into()],
            default_model: "deepseek-chat".into(),
            tavily_api_key: None,
            mcp_servers: Vec::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: None,
        },
        &*ds_env,
    )
    .unwrap_err();
    assert!(
        ds_err
            .message()
            .contains("deepseek-v4-flash and deepseek-v4-pro")
    );

    write_setup_configuration(
        &SetupConfiguration {
            provider_preset: Some(SetupProviderPreset::DeepSeekResponses),
            base_url: "https://api.deepseek.com/v1".into(),
            api_key: "secret".into(),
            model_ids: vec!["deepseek-v4-flash".into()],
            default_model: "deepseek-v4-flash".into(),
            tavily_api_key: None,
            mcp_servers: Vec::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: None,
        },
        &*ds_env,
    )
    .unwrap();
    let ds_reg =
        ProviderRegistry::parse(&fs::read_to_string(ds_dir.join("providers.yaml")).unwrap())
            .unwrap();
    assert_eq!(
        ds_reg.providers[0].responses_profile.as_deref(),
        Some("deepseek-subset-2026-08-19")
    );
    assert_eq!(
        ds_reg.providers[0].responses_transport.as_deref(),
        Some("http")
    );
}

#[test]
fn discovery_failure_manual_model_fallback_mcp_and_save_error_recovery() {
    let env = map_env(&[]);
    let mut state = create_initial_setup_state(&*env, SetupStep::BaseUrl, Locale::En);
    state = transition_setup(
        state,
        SetupAction::SubmitInput("https://api.example.com".into()),
        &*env,
        Locale::En,
    )
    .state;
    let tr = transition_setup(
        state,
        SetupAction::SubmitInput("secret".into()),
        &*env,
        Locale::En,
    );
    assert!(matches!(
        tr.effect,
        Some(SetupEffect::DiscoverModels { .. })
    ));

    // Failure -> DiscoveryError -> Retry -> Failure -> Add model manually
    state = transition_setup(
        tr.state,
        SetupAction::EffectResult(SetupEffectResult::DiscoveryFailed("HTTP 503".into())),
        &*env,
        Locale::En,
    )
    .state;
    assert_eq!(state.step, SetupStep::DiscoveryError);

    let retry = transition_setup(state.clone(), SetupAction::Choose, &*env, Locale::En);
    assert_eq!(retry.state.step, SetupStep::Discovering);
    assert!(matches!(
        retry.effect,
        Some(SetupEffect::DiscoverModels { .. })
    ));

    // Select "Add a model manually" (index 2)
    state.selected_index = 2;
    state = transition_setup(state, SetupAction::Choose, &*env, Locale::En).state;
    assert_eq!(state.step, SetupStep::AddModel);
    state = transition_setup(
        state,
        SetupAction::SubmitInput("manual-model-1".into()),
        &*env,
        Locale::En,
    )
    .state;
    assert_eq!(state.step, SetupStep::Models);
    assert_eq!(state.models, vec!["manual-model-1"]);
    assert_eq!(state.selected_models, vec!["manual-model-1"]);

    // MCP auth back path preserves server draft, and test failure allows retry/edit/save-anyway
    let mut mcp_state = create_initial_setup_state(&*env, SetupStep::McpAuth, Locale::En);
    mcp_state.mcp_draft = SetupMcpServer {
        name: "Research".into(),
        url: "https://mcp.example.com/mcp".into(),
        auth: SetupMcpAuth::None,
        header_name: None,
        secret: None,
        enabled_engines: vec!["etl".into()],
    };
    mcp_state.selected_index = 1; // Bearer
    mcp_state = transition_setup(mcp_state, SetupAction::Choose, &*env, Locale::En).state;
    assert_eq!(mcp_state.step, SetupStep::McpSecret);
    assert_eq!(mcp_state.mcp_draft.auth, SetupMcpAuth::Bearer);
    mcp_state = transition_setup(mcp_state, SetupAction::Back, &*env, Locale::En).state;
    assert_eq!(mcp_state.step, SetupStep::McpAuth);
    mcp_state = transition_setup(mcp_state, SetupAction::Back, &*env, Locale::En).state;
    assert_eq!(mcp_state.step, SetupStep::McpUrl);
    assert_eq!(mcp_state.input.value, "https://mcp.example.com/mcp");
    assert_eq!(mcp_state.mcp_draft.name, "Research");

    // Failed MCP test transitions to McpResult with retry and edit choices
    mcp_state.step = SetupStep::McpTesting;
    mcp_state = transition_setup(
        mcp_state,
        SetupAction::EffectResult(SetupEffectResult::McpTestFailed(
            "connection refused".into(),
        )),
        &*env,
        Locale::En,
    )
    .state;
    assert_eq!(mcp_state.step, SetupStep::McpResult);
    assert_eq!(mcp_state.mcp_test_error, "connection refused");
    mcp_state.selected_index = 1; // Retry test
    let mcp_retry = transition_setup(mcp_state.clone(), SetupAction::Choose, &*env, Locale::En);
    assert_eq!(mcp_retry.state.step, SetupStep::McpTesting);
    assert!(matches!(
        mcp_retry.effect,
        Some(SetupEffect::TestMcp { .. })
    ));

    // Save error -> Back to review preserves entered state -> Retry emits SaveConfiguration
    let mut review_state = create_initial_setup_state(&*env, SetupStep::Review, Locale::En);
    review_state.base_url = "https://api.example.com/v1".into();
    review_state.api_key = "secret".into();
    review_state.selected_models = vec!["model-a".into()];
    review_state.default_model = "model-a".into();
    review_state.project_directory.clear();
    let saving = transition_setup(review_state, SetupAction::Choose, &*env, Locale::En);
    assert!(matches!(
        saving.effect,
        Some(SetupEffect::SaveConfiguration { .. })
    ));
    let mut save_err = transition_setup(
        saving.state,
        SetupAction::EffectResult(SetupEffectResult::SaveFailed("disk full".into())),
        &*env,
        Locale::En,
    )
    .state;
    assert_eq!(save_err.step, SetupStep::SaveError);
    save_err.selected_index = 1; // Back to review
    let back_to_review = transition_setup(save_err, SetupAction::Choose, &*env, Locale::En).state;
    assert_eq!(back_to_review.step, SetupStep::Review);
    assert_eq!(back_to_review.base_url, "https://api.example.com/v1");
    assert_eq!(back_to_review.default_model, "model-a");
}

#[test]
fn explicit_back_choices_and_selection_clamping_across_shorter_lists() {
    let home = if cfg!(windows) {
        r"C:\Users\tester"
    } else {
        "/home/tester"
    };
    let env = map_env(&[("HOME", home), ("USERPROFILE", home)]);
    assert!(setup_choice_supports_back(SetupStep::ProviderProtocol));
    assert!(setup_choice_supports_back(SetupStep::DiscoveryError));
    assert!(setup_choice_supports_back(SetupStep::Review));

    let multi = setup_multi_select_choices(&["model-a".to_owned(), "model-b".to_owned()]);
    assert_eq!(
        setup_multi_select_value_at(&multi, 0).map(String::as_str),
        Some("model-a")
    );
    assert_eq!(setup_multi_select_value_at(&multi, 2), None);
    assert!(setup_multi_select_back_at(&multi, 2));
    assert_eq!(setup_review_back_index(""), 0);
    assert_eq!(setup_review_back_index("/tmp/story"), 1);

    // Returning from 5-item ProviderProtocol (index 4 = Back) to 2-item Welcome resets selection safely.
    let mut state = create_initial_setup_state(&*env, SetupStep::ProviderProtocol, Locale::En);
    state.selected_index = setup_choice_items(&state, Locale::En).len() - 1;
    assert_eq!(state.selected_index, 4);
    state = transition_setup(state, SetupAction::Choose, &*env, Locale::En).state;
    assert_eq!(state.step, SetupStep::Welcome);
    assert!(state.selected_index < setup_choice_items(&state, Locale::En).len());

    // Review Back restores exact ProjectChoice index.
    let mut review = create_initial_setup_state(&*env, SetupStep::Review, Locale::En);
    review.project_directory = "/tmp/story".into();
    review.selected_index = setup_choice_items(&review, Locale::En).len() - 1;
    let back = transition_setup(review, SetupAction::Choose, &*env, Locale::En).state;
    assert_eq!(back.step, SetupStep::ProjectChoice);
    assert_eq!(back.selected_index, 1);

    // Home shorthand expansion and Documents default.
    assert_eq!(
        default_project_directory(&*env),
        PathBuf::from(home)
            .join("Documents")
            .join("PrismVesicle")
            .join("MyFirstProject")
    );
    assert_eq!(
        resolve_project_path("~/Story", &*env),
        PathBuf::from(home).join("Story")
    );
}

#[test]
fn masked_secrets_and_compact_and_wide_rendering_in_en_and_zh_cn() {
    let env = map_env(&[]);

    // Secret masking + Debug redaction
    assert_eq!(mask_value("sk-live-secret"), "••••••••••••••");
    let mut secret_state = create_initial_setup_state(&*env, SetupStep::ApiKey, Locale::En);
    secret_state.api_key = "sk-stored-secret".into();
    secret_state.input = vesicle_setup::SetupInputState::new("sk-typed-secret");
    let frame = render_to_string(&secret_state, 80, 24, Locale::En);
    assert!(frame.contains("•••••••••••••••"));
    assert!(!frame.contains("sk-typed-secret"));
    assert!(!frame.contains("sk-stored-secret"));
    let debug_dump = format!("{secret_state:?}");
    assert!(!debug_dump.contains("sk-typed-secret"));
    assert!(!debug_dump.contains("sk-stored-secret"));

    // Compact-height and multi-select row budgets match contract.
    assert!(setup_uses_compact_height(23, SetupStep::Welcome));
    assert!(!setup_uses_compact_height(24, SetupStep::Welcome));
    assert!(setup_uses_compact_height(24, SetupStep::Review));
    assert!(!setup_uses_compact_height(27, SetupStep::Review));
    assert_eq!(setup_multi_select_visible_row_limit(18), 12);
    assert_eq!(setup_multi_select_visible_row_limit(24), 7);
    assert_eq!(setup_multi_select_visible_row_limit(31), 14);

    // Welcome renders at 80x24 and 120x36 in both en and zh-CN with COMPACT_MARK.
    for (width, height) in [(80, 24), (120, 36), (60, 18), (48, 14), (36, 12)] {
        let welcome_en = create_initial_setup_state(&*env, SetupStep::Welcome, Locale::En);
        let en_frame = render_to_string(&welcome_en, width, height, Locale::En);
        assert!(en_frame.contains("Prism Vesicle Setup"));
        assert!(en_frame.contains("Begin guided setup"));
        if width >= 80 && height >= 24 {
            assert!(
                en_frame.contains(":%@@%:"),
                "COMPACT_MARK should appear at {width}x{height}"
            );
        }

        let welcome_zh = create_initial_setup_state(&*env, SetupStep::Welcome, Locale::ZhCn);
        let zh_frame = render_to_string(&welcome_zh, width, height, Locale::ZhCn);
        assert!(zh_frame.contains("Prism Vesicle 引导配置"));
        assert!(zh_frame.contains("开始引导配置"));
    }

    // Review at 80x24 keeps all choices including Back visible in both locales.
    for locale in [Locale::En, Locale::ZhCn] {
        let mut review = create_initial_setup_state(&*env, SetupStep::Review, locale);
        review.base_url = "https://api.example.com/v1".into();
        review.selected_models = vec!["model-a".into()];
        review.default_model = "model-a".into();
        let review_frame = render_to_string(&review, 80, 24, locale);
        match locale {
            Locale::En => {
                assert!(review_frame.contains("Review and save"));
                assert!(review_frame.contains("Save configuration"));
                assert!(review_frame.contains("Back"));
            }
            Locale::ZhCn => {
                assert!(review_frame.contains("核对并保存"));
                assert!(review_frame.contains("保存配置"));
                assert!(review_frame.contains("返回"));
            }
        }
    }

    // Multi-select scrolls window around selected item.
    let mut models_state = create_initial_setup_state(&*env, SetupStep::Models, Locale::En);
    models_state.models = (0..12).map(|i| format!("model-{i:02}")).collect();
    models_state.selected_models = vec!["model-09".into()];
    models_state.selected_index = 9;
    let multi_frame = render_to_string(&models_state, 80, 24, Locale::En);
    assert!(multi_frame.contains("model-09"));
    assert!(!multi_frame.contains("model-00"));
}

#[test]
fn terminal_title_lifecycle_clears_on_ctrl_c_ctrl_q_and_drop() {
    let env = map_env(&[]);

    // Ctrl+C clears title immediately.
    let writer_c = RecordingTitleWriter::default();
    {
        let mut session = SetupSession::new(
            SetupRunOptions {
                initial_step: SetupStep::Welcome,
                locale: Some(Locale::ZhCn),
                theme_preference: None,
                env: Some(Arc::clone(&env)),
            },
            Some(writer_c.clone()),
            tty_title_config(),
        );
        // Host terminal title is ALWAYS fixed "Prism Vesicle Setup", even under zh-CN.
        assert_eq!(writer_c.snapshot(), vec![SETUP_TITLE]);
        let outcome = session.apply_key(ctrl('c'));
        assert!(matches!(
            outcome,
            SetupSessionStep::Completed(c) if !c.launch && c.write_result.is_none()
        ));
        assert_eq!(writer_c.snapshot(), vec![SETUP_TITLE, ""]);
    }
    // Dropping after explicit clear must not double-clear.
    assert_eq!(writer_c.snapshot(), vec![SETUP_TITLE, ""]);

    // Ctrl+Q exits and clears even while busy (Discovering).
    let writer_q = RecordingTitleWriter::default();
    {
        let mut session = SetupSession::new(
            SetupRunOptions {
                initial_step: SetupStep::Discovering,
                locale: Some(Locale::En),
                theme_preference: None,
                env: Some(Arc::clone(&env)),
            },
            Some(writer_q.clone()),
            tty_title_config(),
        );
        assert_eq!(
            session.apply_key(key(KeyCode::Enter)),
            SetupSessionStep::Continue
        );
        let outcome = session.apply_key(ctrl('q'));
        assert!(matches!(
            outcome,
            SetupSessionStep::Completed(c) if !c.launch
        ));
        assert_eq!(writer_q.snapshot(), vec![SETUP_TITLE, ""]);
    }

    // Scope drop (e.g. error/unwind) still guarantees title clear.
    let writer_drop = RecordingTitleWriter::default();
    {
        let _session = SetupSession::new(
            SetupRunOptions {
                initial_step: SetupStep::BaseUrl,
                locale: Some(Locale::En),
                theme_preference: None,
                env: Some(Arc::clone(&env)),
            },
            Some(writer_drop.clone()),
            tty_title_config(),
        );
        assert_eq!(writer_drop.snapshot(), vec![SETUP_TITLE]);
    }
    assert_eq!(writer_drop.snapshot(), vec![SETUP_TITLE, ""]);
}

async fn spawn_http_once(
    status_line: &'static str,
    extra_headers: &'static str,
    body: &'static str,
) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let response = format!(
        "{status_line}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buf = vec![0u8; 4096];
        let n = socket.read(&mut buf).await.unwrap_or(0);
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn live_discovery_effect_enforces_url_bounds_no_redirects_and_secret_redaction() {
    assert_eq!(
        normalize_openai_base_url("https://api.example.com").unwrap(),
        "https://api.example.com/v1"
    );
    assert_eq!(
        normalize_openai_base_url("http://127.0.0.1:11434").unwrap(),
        "http://127.0.0.1:11434/v1"
    );
    assert!(normalize_openai_base_url("http://api.example.com/v1").is_err());
    assert!(normalize_openai_base_url("https://user:pass@example.com/v1").is_err());

    let executor = LiveSetupEffectExecutor::new(map_env(&[]))
        .with_discovery_limits(Duration::from_secs(5), 64);

    // 1. Successful GET /v1/models with Bearer header.
    let (ok_url, req_task) = spawn_http_once(
        "HTTP/1.1 200 OK",
        "Content-Type: application/json\r\n",
        r#"{"data":[{"id":"zeta"},{"id":"alpha"}]}"#,
    )
    .await;
    let res = executor
        .execute(SetupEffect::DiscoverModels {
            base_url: ok_url.clone(),
            api_key: "loopback-secret".into(),
        })
        .await;
    let raw_req = req_task.await.unwrap();
    assert!(raw_req.starts_with("GET /v1/models HTTP/1.1"));
    assert!(
        raw_req
            .to_ascii_lowercase()
            .contains("authorization: bearer loopback-secret")
    );
    assert_eq!(
        res,
        SetupEffectResult::DiscoverySucceeded(ModelDiscoveryOutput {
            base_url: format!("{ok_url}/v1"),
            endpoint: format!("{ok_url}/v1/models"),
            models: vec!["alpha".into(), "zeta".into()],
        })
    );

    // 2. Credential-bearing 302 redirect is refused.
    let (redir_url, _redir_task) = spawn_http_once(
        "HTTP/1.1 302 Found",
        "Location: https://evil.example/steal\r\n",
        "",
    )
    .await;
    let redir_res = executor
        .execute(SetupEffect::DiscoverModels {
            base_url: redir_url,
            api_key: "top-secret-key".into(),
        })
        .await;
    match redir_res {
        SetupEffectResult::DiscoveryFailed(msg) => {
            assert!(msg.to_ascii_lowercase().contains("redirect"));
            assert!(!msg.contains("top-secret-key"));
        }
        other => panic!("expected redirect failure, got {other:?}"),
    }

    // 3. 401 failure never exposes the API key.
    let (unauth_url, _unauth_task) =
        spawn_http_once("HTTP/1.1 401 Unauthorized", "", "denied").await;
    let unauth_res = executor
        .execute(SetupEffect::DiscoverModels {
            base_url: unauth_url,
            api_key: "super-secret-value".into(),
        })
        .await;
    match unauth_res {
        SetupEffectResult::DiscoveryFailed(msg) => {
            assert!(msg.contains("rejected the API key"));
            assert!(!msg.contains("super-secret-value"));
        }
        other => panic!("expected 401 failure, got {other:?}"),
    }

    // 4. Oversized payload exceeding max_bytes (64) is rejected.
    let (big_url, _big_task) = spawn_http_once(
        "HTTP/1.1 200 OK",
        "Content-Type: application/json\r\n",
        r#"{"data":[{"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}"#,
    )
    .await;
    let big_res = executor
        .execute(SetupEffect::DiscoverModels {
            base_url: big_url,
            api_key: "secret".into(),
        })
        .await;
    match big_res {
        SetupEffectResult::DiscoveryFailed(msg) => {
            assert!(msg.contains("too large"));
        }
        other => panic!("expected too-large failure, got {other:?}"),
    }
}

#[tokio::test]
async fn live_mcp_test_effect_discovers_tools_over_loopback_and_redacts_auth_errors() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let seen_headers = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_headers);

    let server_task = tokio::spawn(async move {
        for _ in 0..8 {
            let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(Duration::from_secs(3), listener.accept()).await
            else {
                break;
            };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let header_end = loop {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break None;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(pos + 4);
                }
            };
            let Some(header_end) = header_end else {
                continue;
            };
            let headers_str = String::from_utf8_lossy(&raw[..header_end]).into_owned();
            let content_len: usize = headers_str
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < header_end + content_len {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
            }
            seen_clone.lock().unwrap().push(headers_str.clone());

            if headers_str.starts_with("DELETE ") || headers_str.starts_with("GET ") {
                let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = socket.write_all(resp.as_bytes()).await;
                let _ = socket.shutdown().await;
                continue;
            }

            let body = &raw[header_end..raw.len().min(header_end + content_len)];
            let json: serde_json::Value =
                serde_json::from_slice(body).unwrap_or(serde_json::Value::Null);
            let method = json.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let id = json.get("id").cloned().unwrap_or(serde_json::json!(1));

            let (status, payload) = match method {
                "server/discover" => (
                    "HTTP/1.1 200 OK",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": "Method not found" }
                    })
                    .to_string(),
                ),
                "initialize" => (
                    "HTTP/1.1 200 OK",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "Loopback Research MCP", "version": "1.0.0" }
                        }
                    })
                    .to_string(),
                ),
                "notifications/initialized" => ("HTTP/1.1 202 Accepted", String::new()),
                "tools/list" => (
                    "HTTP/1.1 200 OK",
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [
                                { "name": "search_notes", "description": "Search notes", "inputSchema": { "type": "object" } },
                                { "name": "fetch_entry", "description": "Fetch entry", "inputSchema": { "type": "object" } }
                            ]
                        }
                    })
                    .to_string(),
                ),
                _ => ("HTTP/1.1 202 Accepted", String::new()),
            };

            let session_header = if method == "server/discover" {
                ""
            } else {
                "Mcp-Session-Id: sess-1\r\n"
            };
            let resp = if payload.is_empty() {
                format!("{status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            } else {
                format!(
                    "{status}\r\nContent-Type: application/json\r\n{session_header}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                )
            };
            let _ = socket.write_all(resp.as_bytes()).await;
            let _ = socket.shutdown().await;
            if method == "tools/list" {
                break;
            }
        }
    });

    let executor = LiveSetupEffectExecutor::new(map_env(&[])).with_mcp_timeout_seconds(5.0);
    let result = executor
        .execute(SetupEffect::TestMcp {
            server: SetupMcpServer {
                name: "Loopback".into(),
                url: format!("http://{addr}/mcp"),
                auth: SetupMcpAuth::Bearer,
                header_name: None,
                secret: Some("mcp-loopback-secret".into()),
                enabled_engines: vec!["etl".into()],
            },
        })
        .await;
    let _ = server_task.await;

    assert_eq!(
        result,
        SetupEffectResult::McpTestSucceeded(McpTestOutput {
            tool_count: 2,
            server_name: Some("Loopback Research MCP".into()),
            era: Some("legacy".into()),
            protocol_version: Some("2025-03-26".into()),
        })
    );
    assert!(seen_headers.lock().unwrap().iter().any(|h| {
        h.to_ascii_lowercase()
            .contains("authorization: bearer mcp-loopback-secret")
    }));

    // 401 failure never leaks MCP secret.
    let (denied_url, _denied_task) =
        spawn_http_once("HTTP/1.1 401 Unauthorized", "", "denied").await;
    let denied = executor
        .execute(SetupEffect::TestMcp {
            server: SetupMcpServer {
                name: "Denied".into(),
                url: format!("{denied_url}/mcp"),
                auth: SetupMcpAuth::CustomHeader,
                header_name: Some("X-API-Key".into()),
                secret: Some("super-secret-mcp-token".into()),
                enabled_engines: vec!["etl".into()],
            },
        })
        .await;
    match denied {
        SetupEffectResult::McpTestFailed(msg) => {
            assert!(!msg.contains("super-secret-mcp-token"));
        }
        other => panic!("expected MCP failure, got {other:?}"),
    }
}

#[test]
fn bare_filename_env_override_resolves_dot_parent_and_rejects_symlinks() {
    let bare_env = map_env(&[("VESICLE_PROVIDERS_FILE", "providers.yaml")]);
    let paths = resolve_setup_config_paths(&*bare_env).expect("resolve bare providers filename");
    assert_eq!(paths.config_dir, PathBuf::from("."));
    assert_eq!(paths.provider_path, PathBuf::from("providers.yaml"));
    assert_eq!(paths.env_path, PathBuf::from("./.env"));
    assert_eq!(paths.permissions_path, PathBuf::from("./permissions.yaml"));
    assert_eq!(paths.mcp_path, PathBuf::from("./mcp.yaml"));

    #[cfg(unix)]
    {
        let temp = TempDir::new().unwrap();
        let config_dir = temp.path().join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let outside = temp.path().join("outside-secret.txt");
        fs::write(&outside, "KEEP_OUTSIDE\n").unwrap();
        std::os::unix::fs::symlink(&outside, config_dir.join(".env")).unwrap();

        let env = map_env(&[("VESICLE_CONFIG_DIR", config_dir.to_str().unwrap())]);
        let err = write_setup_configuration(
            &SetupConfiguration {
                provider_preset: None,
                base_url: "https://api.example.com/v1".into(),
                api_key: "secret".into(),
                model_ids: vec!["model-a".into()],
                default_model: "model-a".into(),
                tavily_api_key: None,
                mcp_servers: Vec::new(),
                permission_mode: SetupPermissionChoice::Momentum,
                project_directory: None,
            },
            &*env,
        )
        .unwrap_err();
        assert!(err.message().to_ascii_lowercase().contains("symlink"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "KEEP_OUTSIDE\n");
    }
}

#[test]
fn altgr_characters_cursor_clamping_paste_collapse_and_zh_cn_base_url_errors() {
    let env = map_env(&[]);
    let mut state = create_initial_setup_state(&*env, SetupStep::Project, Locale::En);
    state.input = SetupInputState::new("C:");

    // Windows AltGr (CONTROL | ALT) inserts printable characters like '\' and '@' without triggering Ctrl shortcuts.
    let altgr = KeyModifiers::CONTROL | KeyModifiers::ALT;
    let outcome = handle_setup_key(&state, KeyEvent::new(KeyCode::Char('\\'), altgr));
    let SetupKeyOutcome::Dispatch(SetupAction::SetInput(next)) = outcome else {
        panic!("AltGr backslash must insert character, got {outcome:?}");
    };
    assert_eq!(next.value, "C:\\");
    state.input = next;

    let outcome = handle_setup_key(&state, KeyEvent::new(KeyCode::Char('@'), altgr));
    let SetupKeyOutcome::Dispatch(SetupAction::SetInput(next)) = outcome else {
        panic!("AltGr @ must insert character, got {outcome:?}");
    };
    assert_eq!(next.value, "C:\\@");
    state.input = next;

    // CONTROL | ALT + 'q' / 'c' / 'a' must NOT trigger Ctrl-only exit or home shortcuts.
    assert!(matches!(
        handle_setup_key(&state, KeyEvent::new(KeyCode::Char('q'), altgr)),
        SetupKeyOutcome::Dispatch(SetupAction::SetInput(ref input)) if input.value == "C:\\@q"
    ));
    assert!(matches!(
        handle_setup_key(&state, KeyEvent::new(KeyCode::Char('c'), altgr)),
        SetupKeyOutcome::Dispatch(SetupAction::SetInput(ref input)) if input.value == "C:\\@c"
    ));
    assert!(matches!(
        handle_setup_key(&state, KeyEvent::new(KeyCode::Char('a'), altgr)),
        SetupKeyOutcome::Dispatch(SetupAction::SetInput(ref input)) if input.value == "C:\\@a"
    ));

    // Consecutive \r\n sequences in pasted text collapse to a single space.
    let pasted = handle_setup_paste(&state, "foo\r\n\r\nbar\n\nbaz");
    assert_eq!(
        pasted,
        Some(SetupAction::SetInput(SetupInputState::new(
            "C:\\@foo bar baz"
        )))
    );

    // Out-of-bounds cursor clamps cleanly on every mutator without panicking.
    let mut oob = SetupInputState {
        value: "hello world".into(),
        cursor: 999,
    };
    oob.delete_word_before_cursor();
    assert_eq!(oob.value, "hello ");
    assert_eq!(oob.cursor, 6);
    oob.cursor = 999;
    oob.backspace();
    assert_eq!(oob.value, "hello");
    assert_eq!(oob.cursor, 5);
    oob.cursor = 999;
    oob.insert_char('!');
    assert_eq!(oob.value, "hello!");
    assert_eq!(oob.cursor, 6);

    // Localized zh-CN BaseUrl validation errors.
    for (bad_url, expected_fragment) in [
        ("", "请输入 Base URL"),
        ("not-a-url", "完整的 http:// 或 https://"),
        ("https://user:pass@api.example.com/v1", "用户名或密码"),
        ("http://api.example.com/v1", "请使用 HTTPS"),
        ("ftp://api.example.com/v1", "必须使用 http:// 或 https://"),
    ] {
        let base = create_initial_setup_state(&*env, SetupStep::BaseUrl, Locale::ZhCn);
        let tr = transition_setup(
            base,
            SetupAction::SubmitInput(bad_url.into()),
            &*env,
            Locale::ZhCn,
        );
        assert_eq!(tr.state.step, SetupStep::BaseUrl);
        assert!(tr.state.status_is_error);
        assert!(
            tr.state.status.contains(expected_fragment),
            "expected {expected_fragment:?} in {:?}",
            tr.state.status
        );
    }
}

#[tokio::test]
async fn invalid_provider_proxy_fails_closed_without_contacting_loopback_server() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let contacted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let contacted_clone = Arc::clone(&contacted);

    let accept_task = tokio::spawn(async move {
        if tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_ok()
        {
            contacted_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let env = map_env(&[("VESICLE_PROVIDER_PROXY", "socks5://127.0.0.1:9999")]);
    let executor = LiveSetupEffectExecutor::new(env);
    let outcome = executor
        .execute(SetupEffect::DiscoverModels {
            base_url: format!("http://{addr}/v1"),
            api_key: "secret-should-not-leak".into(),
        })
        .await;
    let _ = accept_task.await;

    match outcome {
        SetupEffectResult::DiscoveryFailed(msg) => {
            assert!(!msg.contains("secret-should-not-leak"));
            assert!(
                msg.to_ascii_lowercase().contains("proxy")
                    || msg.to_ascii_lowercase().contains("http"),
                "unexpected error message: {msg}"
            );
        }
        other => panic!("expected invalid proxy to fail closed, got {other:?}"),
    }
    assert!(
        !contacted.load(std::sync::atomic::Ordering::SeqCst),
        "discovery must never contact the server when VESICLE_PROVIDER_PROXY is invalid"
    );
}
