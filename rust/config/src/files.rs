use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

use crate::ConfigError;

pub(super) const FILE_LIMIT: usize = 4 * 1024 * 1024;

pub(super) fn read_text(path: &Path) -> Result<Option<String>, ConfigError> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("config.read_failed".into()),
    };
    if !metadata.is_file() {
        return Err("config.regular_file_required".into());
    }
    let file = File::open(path).map_err(|_| "config.read_failed")?;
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
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(".vesicle-config.lock"))
        .map_err(|_| "config.lock_failed")?;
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
    let staged = stage_text(directory, updated, secret)?;
    publish_staged(path, expected, staged)
}

pub(super) fn stage_text(
    directory: &Path,
    updated: &str,
    secret: bool,
) -> Result<tempfile::NamedTempFile, ConfigError> {
    if updated.len() > FILE_LIMIT {
        return Err("config.file_too_large".into());
    }
    let mut staged = tempfile::Builder::new()
        .prefix(".vesicle-config-staging-")
        .tempfile_in(directory)
        .map_err(|_| "config.stage_failed")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(if secret {
                0o600
            } else {
                0o644
            }))
            .map_err(|_| "config.stage_failed")?;
    }
    #[cfg(not(unix))]
    let _ = secret;
    staged
        .write_all(updated.as_bytes())
        .and_then(|_| staged.as_file().sync_all())
        .map_err(|_| "config.write_failed")?;
    Ok(staged)
}

pub(super) fn publish_staged(
    path: &Path,
    expected: Option<&str>,
    staged: tempfile::NamedTempFile,
) -> Result<(), ConfigError> {
    if read_text(path)?.as_deref() != expected {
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
    if read_text(path)?.as_deref() != Some(expected) {
        return Err("config.changed".into());
    }
    fs::remove_file(path).map_err(|_| "config.publish_failed".into())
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
