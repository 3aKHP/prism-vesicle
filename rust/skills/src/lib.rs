//! Agent Skills parsing, discovery, immutable versioned Store, source
//! acquisition, session runtime lifecycle, and read-only `skills/` mount.

pub mod bundle;
pub mod catalog;
pub mod create;
pub mod disabled;
pub mod discovery;
pub mod loader;
pub mod mutex;
pub mod parser;
pub mod paths;
pub mod repo;
pub mod runtime;
pub mod source;
pub mod store;
pub mod types;

pub use bundle::{
    InspectedSkillBundle, SkillBundleError, SkillBundleErrorCode, SkillBundleFile,
    compute_bundle_hash, hash_bundle_directory, inspect_skill_bundle, stage_skill_bundle,
};
pub use catalog::{BuildCatalogOptions, build_catalog, compute_entries_hash};
pub use create::{CreateSkillOptions, CreateSkillResult, CreateSkillScope, create_skill};
pub use disabled::{
    disabled_path_for_scope, project_disabled_path, read_disabled_names, set_disabled,
    user_disabled_path,
};
pub use discovery::{
    DISCOVERY_PRECEDENCE, DiscoverSkillsOptions, DiscoveryResult, discover_skills,
};
pub use loader::{
    LoadSkillOptions, SKILL_FILE_NAME, list_child_skill_roots, load_skill, skill_root_exists,
};
pub use parser::{
    MAX_DESCRIPTION_CHARS, MAX_NAME_LENGTH, MAX_SKILL_FILE_BYTES, MAX_SKILL_LINES,
    is_valid_skill_name, parse_skill_markdown,
};
pub use paths::{
    EnumeratedBundle, EnumeratedResources, MAX_RESOURCES_PER_SKILL, MAX_TEXT_REFERENCE_BYTES,
    SkillFileEntry, assert_safe_relative_path, classify_resource, enumerate_skill_bundle,
    enumerate_skill_resources, is_text_reference, locale_compare, utf8_safe_boundary,
};
pub use repo::{SkillRepoShape, detect_skill_repo};
pub use runtime::*;
pub use source::{
    GitHubHttpClient, GitHubHttpResponse, GitHubSource, InstallSourceOptions, ReqwestGitHubClient,
    SkillUpdateResult, install_from_github, install_from_local_path, install_from_source,
    is_remote_source, parse_github_url, resolve_skill_root, select_skill_roots, update_skill,
};
pub use store::{
    INDEX_SCHEMA, InstallSnapshotOptions, PROVENANCE_SCHEMA, SkillProvenance, SkillSourceKind,
    SkillStoreError, SkillStoreErrorCode, SkillStoreIndex, SkillStoreIndexEntry, install_snapshot,
    install_snapshot_create_only, list_skill_versions, read_active_index, read_provenance,
    rollback_skill, set_active_version, set_skill_enabled, skill_store_directory, uninstall_skill,
};
pub use types::{
    DISCOVERY_SCOPES, LoadedSkill, LoadedSkillContent, LoadedSkillOutcome, OmittedSkill,
    ParseSkillResult, ParsedSkillMarkdown, SKILL_ACTIVATION_KIND, SKILL_CATALOG_RECORD_KIND,
    SKILL_CONTEXT_LOST_KIND, SKILL_REATTACH_KIND, SkillCatalog, SkillCatalogEntry, SkillDiagnostic,
    SkillDiagnosticKind, SkillMetadata, SkillResource, SkillResourceKind, SkillScope,
    SkillToolEvent,
};
