use vesicle_config::{Dotenv, ProviderRegistry};

const EXAMPLE: &str = include_str!("../../../docs/examples/providers.yaml");

#[test]
fn parses_canonical_registry_and_resolves_model_defaults() {
    let registry = ProviderRegistry::parse(EXAMPLE).unwrap();
    assert_eq!(registry.default_provider, "deepseek");
    let default = registry.select(None, None).unwrap();
    assert_eq!(default.model.id, "deepseek-v4-flash");
    let reasoner = registry
        .select(Some("deepseek"), Some("deepseek-reasoner"))
        .unwrap();
    assert_eq!(
        reasoner.model.capabilities.get("reasoningTier"),
        Some(&true)
    );
    assert_eq!(
        reasoner.model.generation.as_ref().unwrap().max_tokens,
        Some(8192.0)
    );
    assert_eq!(
        reasoner
            .model
            .limits
            .as_ref()
            .unwrap()
            .auto_compact
            .as_ref()
            .unwrap()
            .reserve_output_tokens,
        Some(20000.0)
    );
    let local = registry.select(Some("local"), None).unwrap();
    assert_eq!(local.model.id, "qwen3");
}

#[test]
fn file_credential_wins_over_process_and_empty_file_slot_masks_fallback() {
    let source = EXAMPLE.replace("apiKeyEnv: DEEPSEEK_API_KEY", "apiKeyEnv: PATH");
    let registry = ProviderRegistry::parse(&source).unwrap();
    let selection = registry.select(None, None).unwrap();
    let inherited = std::env::var("PATH").unwrap();
    assert_eq!(
        selection.credential(&Dotenv::parse("").unwrap()).as_deref(),
        Some(inherited.as_str())
    );
    assert_eq!(
        selection
            .credential(&Dotenv::parse("PATH=fixture-only").unwrap())
            .as_deref(),
        Some("fixture-only")
    );
    assert_eq!(
        selection
            .credential(&Dotenv::parse("PATH=\"\"").unwrap())
            .as_deref(),
        Some("")
    );
}

#[test]
fn rejects_inline_keys_invalid_profile_combinations_and_unusable_budget() {
    let example = EXAMPLE.replace("\r\n", "\n");
    for (from, to, expected) in [
        (
            "apiKeyEnv: DEEPSEEK_API_KEY",
            "apiKey: synthetic-inline-value",
            "config.inline_api_key",
        ),
        (
            "responsesTransport: http\n    defaultModel: mimo-v2.5-pro",
            "responsesTransport: websocket\n    defaultModel: mimo-v2.5-pro",
            "config.responses_transport_profile_mismatch",
        ),
        (
            "reserveOutputTokens: 20000",
            "reserveOutputTokens: 1000000",
            "config.invalid_auto_compact_budget",
        ),
    ] {
        let source = example.replacen(from, to, 1);
        assert_ne!(source, example);
        let error = ProviderRegistry::parse(&source)
            .err()
            .expect("reject invalid source");
        assert_eq!(error.code, expected);
        assert!(!format!("{error:?}").contains("synthetic-inline-value"));
    }
}

#[test]
fn selected_config_normalizes_url_and_rejects_an_empty_selection() {
    let source = EXAMPLE
        .replace("http://127.0.0.1:11434/v1", "http://127.0.0.1:11434/v1///")
        .replace("      - qwen3", "      - \"\"\n      - qwen3");
    let registry = ProviderRegistry::parse(&source).unwrap();
    assert!(registry.select(Some("local"), None).is_err());
    assert!(registry.select(Some("local"), Some("")).is_err());
    let selection = registry.select(Some("local"), Some("qwen3")).unwrap();
    assert_eq!(selection.profile.base_url, "http://127.0.0.1:11434/v1///");
    assert_eq!(selection.base_url, "http://127.0.0.1:11434/v1");
}
