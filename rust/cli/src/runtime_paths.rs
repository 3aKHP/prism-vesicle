//! Shared runtime asset path resolution for portable, installer, and npm
//! layouts without relying on the invocation working directory.

use std::env;
use std::path::{Path, PathBuf};

/// Resolve the package-owned `host-assets/` directory for a bundle root:
/// delegates directly to `vesicle_harness::host_assets_dir`.
pub fn resolve_host_assets_dir(bundle_root: &Path) -> PathBuf {
    vesicle_harness::host_assets_dir(bundle_root)
}

/// Returns `true` when `VESICLE_BUNDLE_DIR` is explicitly configured in the
/// environment (non-empty). Callers must not bypass `bundled_root()` with a
/// project-directory fallback when this is set.
pub fn has_explicit_bundle_dir() -> bool {
    env::var_os("VESICLE_BUNDLE_DIR").is_some_and(|value| !value.is_empty())
}
