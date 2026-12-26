#![forbid(unsafe_code)]

//! Interactive Guided Setup onboarding wizard and transactional configuration
//! writer for Prism Vesicle.

pub mod config_writer;
pub mod effects;
pub mod runner;
pub mod state;
pub mod views;

pub use config_writer::{
    SetupConfigError, SetupConfigPaths, SetupConfiguration, SetupWriteResult,
    provider_id_from_base_url, resolve_setup_config_paths, serialize_provider_registry,
    set_env_values, write_setup_configuration,
};
pub use effects::{
    EnvLookup, LiveSetupEffectExecutor, SetupEffectExecutor, process_env_lookup, test_mcp_server,
};
pub use runner::{
    SetupKeyOutcome, SetupRunOptions, SetupSession, SetupSessionStep, handle_setup_key,
    handle_setup_paste, resolve_setup_palette, run_setup_wizard,
};
pub use state::{
    ALL_SETUP_STEPS, ENGINE_IDS, McpTestOutput, ModelDiscoveryOutput, ProjectInputReturnStep,
    SetupAction, SetupChoiceItem, SetupCompletion, SetupEffect, SetupEffectResult, SetupInputState,
    SetupMcpAuth, SetupMcpServer, SetupMultiSelectChoice, SetupPermissionChoice,
    SetupProviderPreset, SetupState, SetupStep, SetupTransition, create_initial_setup_state,
    default_project_directory, is_setup_input_step, is_setup_secret_step,
    normalize_openai_base_url, resolve_project_path, setup_choice_items,
    setup_choice_supports_back, setup_is_busy, setup_multi_select_back_at,
    setup_multi_select_choices, setup_multi_select_value_at, setup_review_back_index,
    setup_selection_count, transition_setup,
};
pub use views::{
    mask_value, render_setup_frame, setup_multi_select_visible_row_limit, setup_uses_compact_height,
};
