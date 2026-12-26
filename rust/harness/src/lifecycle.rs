use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    Layout, VerifiedPack, checked_metadata,
    manifest::{hash, identifier, version},
    publish_directory, read_regular, require_directory, verify_pack,
};

const SCHEMA: &str = "prism-vesicle-assets-lock/v1";
const LOCK_LIMIT: usize = 16 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PackIdentity {
    schema: String,
    pub pack_id: String,
    pub pack_version: String,
    pub source_commit: String,
    pub manifest_sha256: String,
    pub adapter_id: String,
    pub adapter_version: String,
    pub adapter_hash: String,
}

impl PackIdentity {
    pub fn of(pack: &VerifiedPack) -> Self {
        let inventory = pack.inventory();
        let manifest = inventory.manifest();
        Self {
            schema: SCHEMA.into(),
            pack_id: manifest.id.clone(),
            pack_version: manifest.version.clone(),
            source_commit: manifest.source_commit.clone(),
            manifest_sha256: inventory.manifest_sha256().into(),
            adapter_id: manifest.driver.adapter_id.clone(),
            adapter_version: manifest.driver.adapter_version.clone(),
            adapter_hash: manifest.driver.adapter_hash.clone(),
        }
    }

    pub fn session_identity(&self) -> serde_json::Value {
        serde_json::json!({
            "packId": self.pack_id, "packVersion": self.pack_version,
            "sourceCommit": self.source_commit, "manifestSha256": self.manifest_sha256,
            "adapterId": self.adapter_id, "adapterVersion": self.adapter_version,
            "adapterHash": self.adapter_hash,
        })
    }
}

pub struct Selection {
    pub managed: bool,
    pub identity: PackIdentity,
    pub pack: VerifiedPack,
    pub baseline_directory: PathBuf,
}

pub fn bundled_root() -> Result<PathBuf, &'static str> {
    if let Some(bundle_dir) = env::var_os("VESICLE_BUNDLE_DIR").filter(|value| !value.is_empty()) {
        let candidate = PathBuf::from(bundle_dir);
        return candidate
            .join("harness-manifest.json")
            .try_exists()
            .ok()
            .filter(|&exists| exists)
            .map(|_| candidate)
            .ok_or("harness.bundle_unavailable");
    }
    let executable = env::current_exe().map_err(|_| "harness.bundle_unavailable")?;
    let directory = executable.parent().ok_or("harness.bundle_unavailable")?;
    // The shipped layout is beside the executable. Cargo's development
    // layout places the binary under target/debug or target/release.
    for candidate in [Some(directory), directory.parent().and_then(Path::parent)]
        .into_iter()
        .flatten()
    {
        if candidate
            .join("harness-manifest.json")
            .try_exists()
            .map_err(|_| "harness.bundle_unavailable")?
        {
            return Ok(candidate.to_owned());
        }
    }
    Err("harness.bundle_unavailable")
}

/// Resolve the package-owned `host-assets/` directory for a bundle root:
/// 1. Explicit non-empty `VESICLE_HOST_ASSETS_DIR` environment override.
/// 2. Sibling `host-assets/` beneath `bundle`.
pub fn host_assets_dir(bundle: &Path) -> PathBuf {
    env::var_os("VESICLE_HOST_ASSETS_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| bundle.join("host-assets"))
}

pub fn load_selection(
    project: &Path,
    configuration: &Path,
    bundle: &Path,
) -> Result<Selection, &'static str> {
    let supplied = read_lock(project)?;
    let (baseline_directory, layout) = match supplied.as_ref() {
        Some(identity) => (
            managed_directory(configuration, &identity.pack_id, &identity.pack_version)?,
            Layout::Managed,
        ),
        None => (bundle.to_owned(), Layout::Bundled),
    };
    let pack = verify_pack(&baseline_directory, layout)?;
    let identity = PackIdentity::of(&pack);
    if supplied.is_some_and(|expected| expected != identity) {
        return Err("harness.lock_identity_mismatch");
    }
    Ok(Selection {
        managed: layout == Layout::Managed,
        identity,
        pack,
        baseline_directory,
    })
}

pub fn install_pack(
    source: &Path,
    configuration: &Path,
) -> Result<(PackIdentity, usize), &'static str> {
    let pack = verify_pack(source, Layout::Managed)?;
    let identity = PackIdentity::of(&pack);
    let destination = managed_directory(configuration, &identity.pack_id, &identity.pack_version)?;
    let family = destination.parent().ok_or("harness.invalid_pack_path")?;
    fs::create_dir_all(configuration).map_err(|_| "harness.store_unavailable")?;
    ensure_directory(&configuration.join("asset-packs"))?;
    ensure_directory(family)?;
    if existing(&destination)? {
        return Err("harness.already_installed");
    }
    let staging = tempfile::Builder::new()
        .prefix(".harness-staging-")
        .tempdir_in(family)
        .map_err(|_| "harness.stage_failed")?;
    let inventory = pack.inventory();
    let asset_count = inventory.manifest().assets.len();
    write_new(
        &staging.path().join("manifest.json"),
        inventory.manifest_source(),
    )?;
    for asset in inventory.manifest().assets.keys() {
        let path = staging.path().join(asset);
        let parent = path.parent().ok_or("harness.invalid_pack_path")?;
        fs::create_dir_all(parent).map_err(|_| "harness.stage_failed")?;
        write_new(
            &path,
            inventory.asset(asset).ok_or("harness.missing_assets")?,
        )?;
    }
    drop(pack);
    let staged = verify_pack(staging.path(), Layout::Managed)?;
    if PackIdentity::of(&staged) != identity {
        return Err("harness.staged_identity_mismatch");
    }
    publish_directory(
        staging.path(),
        &destination,
        "harness.already_installed",
        "harness.install_failed",
    )?;
    Ok((identity, asset_count))
}

pub fn activate_pack(
    project: &Path,
    configuration: &Path,
    id: &str,
    pack_version: &str,
) -> Result<PackIdentity, &'static str> {
    let path = managed_directory(configuration, id, pack_version)?;
    let pack = verify_pack(&path, Layout::Managed)?;
    let identity = PackIdentity::of(&pack);
    if identity.pack_id != id || identity.pack_version != pack_version {
        return Err("harness.installed_identity_mismatch");
    }
    require_directory(project)?;
    let directory = project.join(".vesicle");
    ensure_directory(&directory)?;
    let _guard = lock_project(&directory)?;
    let target = directory.join("assets.lock.json");
    if existing(&target)? {
        checked_metadata(&target)?;
    }
    let mut staged = tempfile::Builder::new()
        .prefix(".harness-lock-")
        .tempfile_in(directory)
        .map_err(|_| "harness.lock_write_failed")?;
    serde_json::to_writer_pretty(&mut staged, &identity)
        .map_err(|_| "harness.lock_write_failed")?;
    staged
        .write_all(b"\n")
        .and_then(|_| staged.as_file().sync_all())
        .map_err(|_| "harness.lock_write_failed")?;
    staged
        .persist(target)
        .map_err(|_| "harness.lock_write_failed")?;
    Ok(identity)
}

pub fn rollback_pack(project: &Path) -> Result<PackIdentity, &'static str> {
    let directory = project.join(".vesicle");
    if !existing(&directory)? {
        return Err("harness.no_active_pack");
    }
    require_directory(&directory)?;
    let _guard = lock_project(&directory)?;
    let previous = read_lock(project)?.ok_or("harness.no_active_pack")?;
    fs::remove_file(directory.join("assets.lock.json"))
        .map_err(|_| "harness.lock_remove_failed")?;
    Ok(previous)
}

fn lock_project(directory: &Path) -> Result<File, &'static str> {
    let path = directory.join(".assets-writer.lock");
    if existing(&path)? && !checked_metadata(&path)?.is_file() {
        return Err("harness.lock_write_failed");
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let file = options
        .open(path)
        .map_err(|_| "harness.lock_write_failed")?;
    let metadata = file.metadata().map_err(|_| "harness.lock_write_failed")?;
    super::require_direct_entry(&metadata)?;
    if !metadata.is_file() {
        return Err("harness.lock_write_failed");
    }
    file.try_lock().map_err(|error| match error {
        fs::TryLockError::WouldBlock => "harness.lock_busy",
        fs::TryLockError::Error(_) => "harness.lock_write_failed",
    })?;
    Ok(file)
}

fn read_lock(project: &Path) -> Result<Option<PackIdentity>, &'static str> {
    let directory = project.join(".vesicle");
    if !existing(&directory)? {
        return Ok(None);
    }
    require_directory(&directory)?;
    let file = directory.join("assets.lock.json");
    if !existing(&file)? {
        return Ok(None);
    }
    let source = read_regular(&file, LOCK_LIMIT)?;
    if !source.trim_ascii_start().starts_with(b"{") {
        return Err("harness.invalid_lock");
    }
    let lock: PackIdentity = serde_json::from_slice(&source).map_err(|_| "harness.invalid_lock")?;
    if lock.schema != SCHEMA
        || !identifier(&lock.pack_id)
        || !version(&lock.pack_version)
        || lock.source_commit.is_empty()
        || lock.adapter_id.is_empty()
        || !version(&lock.adapter_version)
        || !hash(&lock.adapter_hash)
        || !hash(&lock.manifest_sha256)
    {
        return Err("harness.invalid_lock");
    }
    Ok(Some(lock))
}

fn managed_directory(
    configuration: &Path,
    id: &str,
    pack_version: &str,
) -> Result<PathBuf, &'static str> {
    if !identifier(id) || !version(pack_version) {
        return Err("harness.invalid_pack_reference");
    }
    let store = configuration.join("asset-packs");
    let family = store.join(id);
    for directory in [&store, &family] {
        if existing(directory)? {
            require_directory(directory)?;
        }
    }
    Ok(family.join(pack_version))
}

fn existing(path: &Path) -> Result<bool, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err("harness.path_unavailable"),
    }
}

fn ensure_directory(path: &Path) -> Result<(), &'static str> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => require_directory(path),
        Err(_) => Err("harness.create_directory_failed"),
    }
}

fn write_new(path: &Path, content: &[u8]) -> Result<(), &'static str> {
    let mut output = File::create_new(path).map_err(|_| "harness.stage_failed")?;
    output
        .write_all(content)
        .and_then(|_| output.sync_all())
        .map_err(|_| "harness.stage_failed")
}
