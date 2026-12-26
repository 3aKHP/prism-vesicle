//! Shared runtime asset path resolution for portable, installer, and npm
//! layouts without relying on the invocation working directory.

use std::env;
use std::path::{Path, PathBuf};

/// Resolve the package-owned `host-assets/` directory for a bundle root:
/// 1. Explicit non-empty `VESICLE_HOST_ASSETS_DIR` environment variable.
/// 2. Sibling `host-assets/` beneath `bundle_root`.
pub fn resolve_host_assets_dir(bundle_root: &Path) -> PathBuf {
    env::var_os("VESICLE_HOST_ASSETS_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| bundle_root.join("host-assets"))
}

/// Best-effort `host-assets/` directory resolution when a bundle root has not
/// already been loaded: checks `VESICLE_HOST_ASSETS_DIR` first, then
/// `<bundled_root()>/host-assets`.
pub fn resolve_host_assets_dir_opt() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("VESICLE_HOST_ASSETS_DIR").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    vesicle_harness::bundled_root()
        .ok()
        .map(|root| resolve_host_assets_dir(&root))
}

/// Returns `true` when `VESICLE_BUNDLE_DIR` is explicitly configured in the
/// environment (non-empty). Callers must not bypass `bundled_root()` with a
/// project-directory fallback when this is set.
pub fn has_explicit_bundle_dir() -> bool {
    env::var_os("VESICLE_BUNDLE_DIR").is_some_and(|value| !value.is_empty())
}
