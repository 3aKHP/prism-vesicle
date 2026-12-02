use std::{fmt::Write, fs, io, path::Path};

use vesicle_harness::AssetStack;

const ROOTS: [&str; 6] = [
    "source_materials",
    "workspace",
    "novels",
    "reports",
    "test_runs",
    "tmp",
];

pub(super) fn compose(project: &Path, assets: &AssetStack<'_>) -> String {
    let mut block = "<project_state>\nBounded snapshot captured when this turn or delegated task started. File tools may make it stale; query a path again when current state matters.\nThe model-visible filesystem has these logical roots:\n".to_owned();
    let status = assets.effective_files("assets").map_or_else(
        |_| "inaccessible".into(),
        |paths| {
            let files = paths
                .iter()
                .filter(|path| path.matches('/').count() <= 5)
                .count();
            format_counts(files, 0, files < paths.len() || files > 1_000)
        },
    );
    let _ = writeln!(block, "- assets (read-only): {status}");
    for root in ROOTS {
        let _ = writeln!(block, "- {root}: {}", count(&project.join(root)));
    }
    block.push_str("Use list_directory with path '.' to query this virtual root. The host project root and its infrastructure are not exposed.\nProject-root VESICLE.md and VESICLE.<engine>.md are host-managed Persistent Instructions, not file-tool paths.\n</project_state>");
    block
}

fn count(root: &Path) -> String {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() && !redirected(&metadata) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return "absent".into(),
        _ => return "inaccessible".into(),
    }
    let Ok(root_entries) = fs::read_dir(root) else {
        return "inaccessible".into();
    };
    let mut pending = vec![(root_entries, 0_u8)];
    let mut files = 0;
    let mut entries = 0;
    let mut directories = 1;
    let mut others = 0;
    let mut truncated = false;
    while let Some((directory, depth)) = pending.pop() {
        for entry in directory.flatten() {
            if matches!(entry.file_name().to_str(), Some(".gitkeep" | ".vesicle")) {
                continue;
            }
            entries += 1;
            if entries > 1_024 {
                return format_counts(files, others, true);
            }
            let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.is_file() && !redirected(&metadata) {
                files += 1;
            } else {
                others += 1;
                if metadata.is_dir() && !redirected(&metadata) {
                    if depth < 4 && directories < 64 {
                        if let Ok(children) = fs::read_dir(entry.path()) {
                            pending.push((children, depth + 1));
                            directories += 1;
                        }
                    } else {
                        truncated = true;
                    }
                }
            }
        }
    }
    format_counts(files, others, truncated || files > 1_000)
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

fn redirected(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    false
}
