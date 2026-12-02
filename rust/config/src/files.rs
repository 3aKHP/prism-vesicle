use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

use crate::ConfigError;

pub(super) const FILE_LIMIT: usize = 4 * 1024 * 1024;
const LOCK_NAME: &str = ".vesicle-config.lock";

pub(super) fn read_text(path: &Path) -> Result<Option<String>, ConfigError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("config.read_failed".into()),
    };
    if !metadata.is_file() {
        return Err("config.regular_file_required".into());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(path).map_err(|_| "config.read_failed")?;
    read_open_file(file).map(Some)
}

pub(super) fn read_open_file(file: File) -> Result<String, ConfigError> {
    if !file.metadata().map_err(|_| "config.read_failed")?.is_file() {
        return Err("config.regular_file_required".into());
    }
    let mut bytes = Vec::new();
    file.take(FILE_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "config.read_failed")?;
    if bytes.len() > FILE_LIMIT {
        return Err("config.file_too_large".into());
    }
    String::from_utf8(bytes).map_err(|_| "config.invalid_utf8".into())
}

pub(super) fn lock_directory(directory: &Path) -> Result<File, ConfigError> {
    fs::create_dir_all(directory).map_err(|_| "config.create_directory_failed")?;
    let mut options = File::options();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.custom_flags(flags.bits() as i32).mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let lock = options
        .open(directory.join(LOCK_NAME))
        .map_err(|_| "config.lock_failed")?;
    if !direct_file(&lock.metadata().map_err(|_| "config.lock_failed")?) {
        return Err("config.lock_failed".into());
    }
    lock.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => "config.busy",
        std::fs::TryLockError::Error(_) => "config.lock_failed",
    })?;
    // The file stays in place so competing processes always lock the same file.
    Ok(lock)
}

pub(super) fn write_secret(
    path: &Path,
    directory: &Path,
    expected: Option<&str>,
    updated: &str,
) -> Result<(), ConfigError> {
    publish_text(path, directory, expected, updated, true)
}

pub(super) fn publish_text(
    path: &Path,
    directory: &Path,
    expected: Option<&str>,
    updated: &str,
    secret: bool,
) -> Result<(), ConfigError> {
    let staged = stage_text(path, directory, updated, secret)?;
    publish_staged(path, expected, staged)
}

pub(super) fn stage_text(
    path: &Path,
    directory: &Path,
    updated: &str,
    secret: bool,
) -> Result<tempfile::NamedTempFile, ConfigError> {
    let previous = writable_target(path)?;
    if updated.len() > FILE_LIMIT {
        return Err("config.file_too_large".into());
    }
    let mut staged = tempfile::Builder::new()
        .prefix(".vesicle-config-staging-")
        .tempfile_in(directory)
        .map_err(|_| "config.stage_failed")?;
    staged
        .write_all(updated.as_bytes())
        .map_err(|_| "config.write_failed")?;
    #[cfg(unix)]
    if !secret && let Some(previous) = previous {
        use std::os::unix::fs::PermissionsExt;
        let permissions = fs::Permissions::from_mode(previous.permissions().mode() & 0o777);
        staged
            .as_file()
            .set_permissions(permissions)
            .map_err(|_| "config.stage_failed")?;
    }
    #[cfg(not(unix))]
    let _ = (previous, secret);
    staged
        .as_file()
        .sync_all()
        .map_err(|_| "config.write_failed")?;
    Ok(staged)
}

pub(super) fn publish_staged(
    path: &Path,
    expected: Option<&str>,
    staged: tempfile::NamedTempFile,
) -> Result<(), ConfigError> {
    if read_for_edit(path)?.as_deref() != expected {
        return Err("config.changed".into());
    }
    if expected.is_some() {
        staged.persist(path).map_err(|_| "config.publish_failed")?;
    } else {
        staged
            .persist_noclobber(path)
            .map_err(|_| "config.publish_failed")?;
    }
    Ok(())
}

pub(super) fn remove_text(path: &Path, expected: &str) -> Result<(), ConfigError> {
    if read_for_edit(path)?.as_deref() != Some(expected) {
        return Err("config.changed".into());
    }
    fs::remove_file(path).map_err(|_| "config.publish_failed".into())
}

pub(super) fn read_for_edit(path: &Path) -> Result<Option<String>, ConfigError> {
    if writable_target(path)?.is_none() {
        return Ok(None);
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.custom_flags(flags.bits() as i32);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path).map_err(|_| "config.read_failed")?;
    if !direct_file(&file.metadata().map_err(|_| "config.read_failed")?) {
        return Err("config.redirected_target".into());
    }
    read_open_file(file).map(Some)
}

fn writable_target(path: &Path) -> Result<Option<fs::Metadata>, ConfigError> {
    if path.file_name().is_none_or(|name| {
        let name = name.to_string_lossy();
        name.eq_ignore_ascii_case(LOCK_NAME) || name.starts_with(".vesicle-config-staging-")
    }) {
        return Err("config.invalid_write_target".into());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if direct_file(&metadata) => Ok(Some(metadata)),
        Ok(_) => Err("config.redirected_target".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("config.read_failed".into()),
    }
}

fn direct_file(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x0400 != 0 {
            return false;
        }
    }
    metadata.is_file() && !metadata.file_type().is_symlink()
}

pub(super) fn parent(path: &Path) -> Result<&Path, ConfigError> {
    path.parent()
        .map(|parent| {
            if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            }
        })
        .ok_or_else(|| "config.invalid_path".into())
}
