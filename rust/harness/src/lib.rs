mod ledger;
mod lifecycle;
mod manifest;
mod overlays;
mod profile;
mod quality;

pub use lifecycle::{
    PackIdentity, Selection, activate_pack, bundled_root, host_assets_dir, install_pack,
    load_selection, rollback_pack,
};
pub use overlays::{Asset, AssetMetadata, AssetSource, AssetStack, LayerStatus};
pub use profile::{AgentProfile, EngineProfile, VerifiedPack, parse_engine_profile, verify_pack};

use std::{
    collections::BTreeMap,
    fs::{self, File, Metadata},
    io::Read,
    path::{Path, PathBuf},
};

pub use manifest::{Driver, Manifest, QualityMode, RuleModule, SourceState, UniqueMap};
use sha2::{Digest, Sha256};

const FILE_LIMIT: usize = 64 * 1024 * 1024;
const MANIFEST_LIMIT: usize = 4 * 1024 * 1024;
const INVENTORY_LIMIT: usize = 256 * 1024 * 1024;
const ENTRY_LIMIT: usize = 16_384;
const DEPTH_LIMIT: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Bundled,
    Managed,
}

fn publish_directory(
    stage: &Path,
    target: &Path,
    conflict: &'static str,
    failed: &'static str,
) -> Result<(), &'static str> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    ))]
    let result = rustix::fs::renameat_with(
        rustix::fs::CWD,
        stage,
        rustix::fs::CWD,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(std::io::Error::from);
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    )))]
    let result = fs::rename(stage, target);
    result.map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists || fs::symlink_metadata(target).is_ok()
        {
            conflict
        } else {
            failed
        }
    })
}

/// A byte-verified snapshot. Consumers can read the verified bytes without
/// reopening a changed source file or a replacement symlink.
pub struct Inventory {
    manifest: Manifest,
    manifest_sha256: String,
    manifest_source: Vec<u8>,
    assets: BTreeMap<String, Vec<u8>>,
}

impl Inventory {
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn manifest_sha256(&self) -> &str {
        &self.manifest_sha256
    }

    pub fn manifest_source(&self) -> &[u8] {
        &self.manifest_source
    }

    pub fn asset(&self, logical_path: &str) -> Option<&[u8]> {
        self.assets.get(logical_path).map(Vec::as_slice)
    }
}

pub fn verify_inventory(root: &Path, layout: Layout) -> Result<Inventory, &'static str> {
    // lstat follows a final directory link if trailing separators or /. are
    // present. Strip inert components while retaining parent traversal.
    let root: PathBuf = root.components().collect();
    require_directory(&root)?;
    let base = root
        .canonicalize()
        .map_err(|_| "harness.root_unavailable")?;
    let manifest_file = match layout {
        Layout::Bundled => "harness-manifest.json",
        Layout::Managed => "manifest.json",
    };
    let manifest_source = read_regular(&base.join(manifest_file), MANIFEST_LIMIT)?;
    let manifest = manifest::parse(&manifest_source)?;
    let start = match layout {
        Layout::Bundled => base.join("assets"),
        Layout::Managed => base.clone(),
    };
    require_directory(&start)?;
    let mut paths = collect_files(&base, start)?;
    if layout == Layout::Managed && paths.remove(manifest_file).is_none() {
        return Err("harness.missing_manifest");
    }
    if manifest.assets.keys().any(|path| !paths.contains_key(path)) {
        return Err("harness.missing_assets");
    }
    if paths.len() != manifest.assets.len() {
        return Err("harness.unlisted_assets");
    }

    let mut total = 0;
    let mut assets = BTreeMap::new();
    for (name, path) in paths {
        let canonical = path
            .canonicalize()
            .map_err(|_| "harness.asset_unavailable")?;
        if !canonical.starts_with(&base) {
            return Err("harness.redirected_entry");
        }
        let source = read_regular(&path, FILE_LIMIT.min(INVENTORY_LIMIT - total))?;
        if manifest.assets.get(&name) != Some(&digest(&source)) {
            return Err("harness.asset_hash_mismatch");
        }
        total += source.len();
        assets.insert(name, source);
    }
    Ok(Inventory {
        manifest,
        manifest_sha256: digest(&manifest_source),
        manifest_source,
        assets,
    })
}

fn collect_files(base: &Path, start: PathBuf) -> Result<BTreeMap<String, PathBuf>, &'static str> {
    let mut paths = BTreeMap::new();
    let mut todo = vec![(start, 0)];
    let mut count = 0;
    while let Some((directory, depth)) = todo.pop() {
        if depth > DEPTH_LIMIT {
            return Err("harness.inventory_limit");
        }
        require_directory(&directory)?;
        for entry in fs::read_dir(directory).map_err(|_| "harness.inventory_unavailable")? {
            let path = entry.map_err(|_| "harness.inventory_unavailable")?.path();
            count += 1;
            if count > ENTRY_LIMIT {
                return Err("harness.inventory_limit");
            }
            let metadata = checked_metadata(&path)?;
            if metadata.is_dir() {
                todo.push((path, depth + 1));
            } else if metadata.is_file() {
                let relative = path
                    .strip_prefix(base)
                    .map_err(|_| "harness.invalid_path")?;
                let name = relative
                    .components()
                    .map(|part| {
                        part.as_os_str()
                            .to_str()
                            .filter(|name| !name.contains('\\'))
                            .ok_or("harness.invalid_path")
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .join("/");
                paths.insert(name, path);
            } else {
                return Err("harness.unsupported_entry");
            }
        }
    }
    Ok(paths)
}

fn require_directory(path: &Path) -> Result<(), &'static str> {
    if !checked_metadata(path)?.is_dir() {
        return Err("harness.directory_required");
    }
    Ok(())
}

fn checked_metadata(path: &Path) -> Result<Metadata, &'static str> {
    let info = fs::symlink_metadata(path).map_err(|_| "harness.entry_unavailable")?;
    require_direct_entry(&info)?;
    Ok(info)
}

fn require_direct_entry(info: &Metadata) -> Result<(), &'static str> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if info.file_attributes() & 0x400 != 0 {
            return Err("harness.redirected_entry");
        }
    }
    if info.file_type().is_symlink() {
        return Err("harness.redirected_entry");
    }
    Ok(())
}

pub fn read_regular(path: &Path, limit: usize) -> Result<Vec<u8>, &'static str> {
    let metadata = checked_metadata(path)?;
    if !metadata.is_file() {
        return Err("harness.regular_file_required");
    }
    if metadata.len() > limit as u64 {
        return Err("harness.inventory_limit");
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|_| "harness.read_failed")?;
    let opened = file.metadata().map_err(|_| "harness.read_failed")?;
    require_direct_entry(&opened)?;
    if !opened.is_file() {
        return Err("harness.regular_file_required");
    }
    if opened.len() > limit as u64 {
        return Err("harness.inventory_limit");
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "harness.read_failed")?;
    if bytes.len() > limit {
        return Err("harness.inventory_limit");
    }
    let current = checked_metadata(path)?;
    if !current.is_file() || current.len() != bytes.len() as u64 {
        return Err("harness.asset_changed");
    }
    Ok(bytes)
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
