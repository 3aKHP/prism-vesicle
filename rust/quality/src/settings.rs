//! Quality settings ownership lives in `vesicle-config`; re-exported here for callers.

pub use vesicle_config::{
    DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ExperimentalQualityMode, ExperimentalQualitySettings,
    ExperimentalQualitySettingsInput, MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS,
    MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ProviderIdentityInput, load_experimental_quality_settings,
    parse_experimental_quality_settings, quality_settings_path,
    render_experimental_quality_settings, resolved_profile_identity,
    write_experimental_quality_settings,
};
