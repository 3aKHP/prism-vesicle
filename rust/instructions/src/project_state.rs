use std::{fmt::Write, path::Path};

use vesicle_harness::AssetStack;

use vesicle_tools::{observe_project_state_root, roots::MODEL_READABLE_ROOTS};

use crate::open_root;

pub fn compose_project_state_block(project: &Path, assets: &AssetStack<'_>) -> String {
    let mut block = "<project_state>\nBounded snapshot captured when this turn or delegated task started. File tools may make it stale; query a path again when current state matters.\nThe model-visible filesystem has these logical roots:\n".to_owned();
    let directory = open_root(project);
    for root in MODEL_READABLE_ROOTS {
        let status = match directory
            .as_ref()
            .map(|project| observe_project_state_root(project, assets, root))
        {
            Ok(Ok(Some(observed))) => format_counts(
                observed.files,
                observed.non_files,
                observed.truncated || observed.files > 1000,
            ),
            Ok(Ok(None)) => "absent".into(),
            _ => "inaccessible".into(),
        };
        let label = if root == "assets" {
            "assets (read-only)"
        } else {
            root
        };
        let _ = writeln!(block, "- {label}: {status}");
    }
    block.push_str("Use list_directory with path '.' to query this virtual root. The host project root and its infrastructure are not exposed.\nProject-root VESICLE.md and VESICLE.<engine>.md are host-managed Persistent Instructions, not file-tool paths.\n</project_state>");
    block
}

fn format_counts(files: usize, others: usize, truncated: bool) -> String {
    match (files.min(1_000), others, truncated) {
        (0, _, true) => "0 observed files (scan truncated)".into(),
        (0, 0, false) => "empty (0 files)".into(),
        (0, _, false) => "0 files (contains directories or other entries)".into(),
        (files, _, _) => format!(
            "{}{files} file{}",
            if truncated { "at least " } else { "" },
            if files == 1 { "" } else { "s" }
        ),
    }
}
