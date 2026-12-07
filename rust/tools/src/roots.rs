use std::{fs, path::Path};

pub const SOURCE_ROOTS: [&str; 1] = ["source_materials"];
pub const ARTIFACT_ROOTS: [&str; 4] = ["workspace", "novels", "reports", "test_runs"];
pub const SCRATCH_ROOTS: [&str; 1] = ["tmp"];

const fn concat<const LEFT: usize, const RIGHT: usize, const TOTAL: usize>(
    left: [&'static str; LEFT],
    right: [&'static str; RIGHT],
) -> [&'static str; TOTAL] {
    assert!(LEFT + RIGHT == TOTAL);
    let mut roots = [""; TOTAL];
    let mut i = 0;
    while i < TOTAL {
        roots[i] = if i < LEFT { left[i] } else { right[i - LEFT] };
        i += 1;
    }
    roots
}

pub const PROJECT_CONTENT_ROOTS: [&str; 5] = concat(SOURCE_ROOTS, ARTIFACT_ROOTS);
pub const MODEL_WRITABLE_ROOTS: [&str; 6] = concat(PROJECT_CONTENT_ROOTS, SCRATCH_ROOTS);
pub const MODEL_READABLE_ROOTS: [&str; 7] = concat(["assets"], MODEL_WRITABLE_ROOTS);

/// Check a persisted, slash-separated path against the writable roots.
pub fn is_writable_project_path(path: &str) -> bool {
    path.split('/')
        .all(crate::path_policy::valid_native_component)
        && path
            .split('/')
            .next()
            .is_some_and(|root| MODEL_WRITABLE_ROOTS.contains(&root))
}

/// First segment of an unambiguous project-relative path.
pub fn project_path_root(path: &str) -> Option<&str> {
    let mut parts = path.split(['/', '\\']);
    let first = parts.next()?;
    if first.contains(':')
        || path.contains('\0')
        || matches!(first, "" | "." | "..")
        || parts.any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    Some(first)
}

pub fn is_scratch_project_path(path: &str) -> bool {
    project_path_root(path).is_some_and(|root| SCRATCH_ROOTS.contains(&root))
}

pub fn artifact_root_index(path: &str) -> usize {
    let root = path.split('/').next().unwrap_or_default();
    ARTIFACT_ROOTS
        .iter()
        .position(|candidate| *candidate == root)
        .unwrap_or(ARTIFACT_ROOTS.len())
}

#[derive(Debug)]
pub struct RootCreationFailure {
    pub root: &'static str,
    pub error: std::io::Error,
}

/// Best-effort initialization for a new session.
pub fn ensure_writable_roots(project: &Path) -> Vec<RootCreationFailure> {
    MODEL_WRITABLE_ROOTS
        .into_iter()
        .filter_map(|root| {
            let path = project.join(root);
            let result = fs::create_dir(&path).or_else(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&path)
                        .is_ok_and(|info| crate::path_policy::real_directory(&info))
                {
                    Ok(())
                } else {
                    Err(error)
                }
            });
            result
                .err()
                .map(|error| RootCreationFailure { root, error })
        })
        .collect()
}
