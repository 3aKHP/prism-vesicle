pub mod activation;
pub mod compaction;
pub mod context;
pub mod draft;
pub mod host_activate;
pub mod mount;
pub mod refresh;
pub mod snapshot;
pub mod sources;
pub mod tools;

pub use activation::{ActivatedSkillEntry, ActivationRegistry, derive_session_activations};
pub use compaction::{
    SKILL_REATTACH_BUDGET_BYTES, SkillCompactionReattach, prepare_skill_compaction_reattach,
};
pub use context::{
    SessionCatalogRegistry, compose_skill_catalog_block, eligible_catalog_hashes,
    eligible_catalog_names, load_persisted_catalog_snapshot, reresolve_from_snapshot,
    resolve_engine_eligible_catalog, resolve_session_catalog_preview,
};
pub use draft::{
    DraftDiagnostic, SKILL_DRAFT_SCHEMA, SkillDraftError, SkillDraftErrorCode,
    SkillDraftInspection, SkillDraftPublication, SkillDraftTarget, inspect_skill_draft,
    publish_skill_draft,
};
pub use host_activate::{
    ActivateSkillForSessionOptions, HostSkillActivation, SkillActivationMode,
    activate_skill_for_session,
};
pub use mount::SessionSkillMount;
pub use refresh::{
    SessionSkillCatalogRefresh, SkillCatalogDrift, SkillCatalogDriftEvent,
    compute_skill_catalog_drift, refresh_session_skill_catalog,
};
pub use snapshot::{
    SkillCatalogSnapshot, SkillCatalogSnapshotEntry, is_meaningful_skill_catalog_snapshot,
    parse_skill_catalog_snapshot, snapshot_skill_catalog,
};
pub use sources::{
    FilesystemSkillCounts, FilesystemSkillInspection, ResolveFilesystemSkillsOptions,
    ResolvedSkillCatalog, catalog_names, resolve_filesystem_skills, resolve_skill_catalog,
};
pub use tools::{
    ActivationBlockStatus, ENV_HOST_CONFIG_DIR, ENV_SELF_ENTRYPOINT, ENV_SELF_EXECUTABLE,
    SkillToolResult, SkillToolRuntimeOptions, create_activate_skill_tool_definition,
    default_self_invocation_env, execute_activate_skill, execute_read_skill_resource,
    execute_run_skill_script, format_skill_activation_block, read_skill_resource_tool_definition,
    resolve_active_skill, resolve_skill_file, run_skill_script_tool_definition,
    rust_self_invocation_env,
};
