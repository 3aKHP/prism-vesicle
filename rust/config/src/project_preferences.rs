use std::{
    env,
    fs::File,
    path::{Path, PathBuf},
};

use crate::{ConfigError, files::read_open_file};

pub(super) fn preferences_file() -> Result<String, ConfigError> {
    env::current_dir()
        .map_err(|_| "config.project_unavailable")?
        .join(".vesicle")
        .join("preferences.yaml")
        .into_os_string()
        .into_string()
        .map_err(|_| "config.non_unicode_path".into())
}

pub(super) struct PreferenceDirectory {
    pub path: PathBuf,
    _directory: File,
    #[cfg(windows)]
    _root: File,
}

#[cfg(target_os = "linux")]
pub(super) fn pin_write_directory(path: &Path) -> Result<PreferenceDirectory, ConfigError> {
    use rustix::{
        fs::{CWD, Mode, OFlags, mkdirat, openat},
        io::Errno,
    };

    let project_root = path
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."));
    let root_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let directory_flags = root_flags | OFlags::NOFOLLOW;
    let root = openat(CWD, project_root, root_flags, Mode::empty())
        .map_err(|_| "config.project_unavailable")?;
    match mkdirat(&root, ".vesicle", Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(_) => return Err("config.create_directory_failed".into()),
    }
    let directory =
        openat(&root, ".vesicle", directory_flags, Mode::empty()).map_err(|error| match error {
            Errno::LOOP | Errno::NOTDIR => "config.preferences_redirected",
            _ => "config.read_failed",
        })?;
    let path = {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()))
    };
    Ok(PreferenceDirectory {
        path,
        _directory: File::from(directory),
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn pin_write_directory(_path: &Path) -> Result<PreferenceDirectory, ConfigError> {
    Err("config.preferences_write_platform_unsupported".into())
}

#[cfg(windows)]
pub(super) fn pin_write_directory(path: &Path) -> Result<PreferenceDirectory, ConfigError> {
    use std::{fs, io};

    let directory = path.parent().ok_or("config.invalid_path")?;
    let root = directory.parent().ok_or("config.invalid_path")?;
    let root = open_windows(root, true, true)?.ok_or("config.project_unavailable")?;
    match fs::create_dir(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("config.create_directory_failed".into()),
    }
    let held = open_windows(directory, true, true)?.ok_or("config.read_failed")?;
    Ok(PreferenceDirectory {
        path: directory.to_owned(),
        _directory: held,
        _root: root,
    })
}

#[cfg(unix)]
pub(super) fn read_preferences(path: &Path) -> Result<Option<String>, ConfigError> {
    let project_root = path
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."));
    read_preferences_in(project_root)
}

#[cfg(unix)]
pub(super) fn read_preferences_in(project_root: &Path) -> Result<Option<String>, ConfigError> {
    use rustix::{
        fs::{CWD, Mode, OFlags, openat},
        io::Errno,
    };

    #[cfg(target_os = "linux")]
    let lookup = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let lookup = OFlags::RDONLY;
    let root_flags = lookup | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let directory_flags = root_flags | OFlags::NOFOLLOW;
    let root =
        openat(CWD, project_root, root_flags, Mode::empty()).map_err(|_| "config.read_failed")?;
    let directory = match openat(&root, ".vesicle", directory_flags, Mode::empty()) {
        Ok(directory) => directory,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP | Errno::NOTDIR) => return Err("config.preferences_redirected".into()),
        Err(_) => return Err("config.read_failed".into()),
    };
    let file = match openat(
        &directory,
        "preferences.yaml",
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(None),
        Err(Errno::LOOP) => return Err("config.preferences_redirected".into()),
        Err(_) => return Err("config.read_failed".into()),
    };
    read_open_file(File::from(file)).map(Some)
}

#[cfg(windows)]
pub(super) fn read_preferences_in(project_root: &Path) -> Result<Option<String>, ConfigError> {
    read_preferences(&project_root.join(".vesicle").join("preferences.yaml"))
}

#[cfg(windows)]
pub(super) fn read_preferences(path: &Path) -> Result<Option<String>, ConfigError> {
    let directory = path.parent().ok_or("config.invalid_path")?;
    let root = directory.parent().ok_or("config.invalid_path")?;
    // Keep both names stable while opening the file.
    let _root = open_windows(root, true, false)?.ok_or("config.project_unavailable")?;
    let Some(_directory) = open_windows(directory, true, false)? else {
        return Ok(None);
    };
    open_windows(path, false, false)?
        .map(read_open_file)
        .transpose()
}

#[cfg(windows)]
fn open_windows(path: &Path, directory: bool, writer: bool) -> Result<Option<File>, ConfigError> {
    use std::{
        io,
        os::windows::fs::{MetadataExt, OpenOptionsExt},
    };

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    let mut options = File::options();
    let share = FILE_SHARE_READ | if writer { FILE_SHARE_WRITE } else { 0 };
    options.read(true).share_mode(share).custom_flags(
        FILE_FLAG_OPEN_REPARSE_POINT
            | if directory {
                FILE_FLAG_BACKUP_SEMANTICS
            } else {
                0
            },
    );
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("config.read_failed".into()),
    };
    let metadata = file.metadata().map_err(|_| "config.read_failed")?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err("config.preferences_redirected".into());
    }
    if directory != metadata.is_dir() {
        return Err("config.invalid_path".into());
    }
    Ok(Some(file))
}
