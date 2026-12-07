use std::{ffi::OsString, fs::File, io, path::Path};

#[cfg(not(unix))]
use std::{fs, fs::Metadata, path::PathBuf};

#[cfg(unix)]
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags},
    io::Errno,
};

use crate::SessionError;

pub(crate) enum FileAccess {
    Read,
    Update,
    Create,
    Lock,
}

pub(crate) struct Directory {
    #[cfg(unix)]
    handle: File,
    #[cfg(not(unix))]
    path: PathBuf,
}

impl Directory {
    #[cfg(unix)]
    pub(crate) fn open(root: &Path, create: bool) -> Result<Self, SessionError> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut handle = fs::open(root, flags, Mode::empty())
            .map_err(io::Error::from)
            .map_err(SessionError::io)?;
        for segment in [".vesicle", "sessions"] {
            if create {
                match fs::mkdirat(&handle, segment, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(SessionError::io(error.into())),
                }
            }
            handle = fs::openat(&handle, segment, flags | OFlags::NOFOLLOW, Mode::empty())
                .map_err(|error| match error {
                    Errno::LOOP | Errno::NOTDIR => unsafe_path(),
                    _ => SessionError::io(error.into()),
                })?;
        }
        Ok(Self {
            handle: File::from(handle),
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn open(root: &Path, create: bool) -> Result<Self, SessionError> {
        let root = fs::canonicalize(root).map_err(SessionError::io)?;
        let mut path = root.clone();
        for segment in [".vesicle", "sessions"] {
            path.push(segment);
            if create {
                match fs::create_dir(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(SessionError::io(error)),
                }
            }
            if !check(&path, true, SessionError::io)? {
                return Err(SessionError::new(
                    "session.not_found",
                    "Session directory does not exist.",
                ));
            }
            if !fs::canonicalize(&path)
                .map_err(SessionError::io)?
                .starts_with(&root)
            {
                return Err(unsafe_path());
            }
        }
        Ok(Self { path })
    }

    #[cfg(unix)]
    pub(crate) fn open_file(&self, name: &str, access: FileAccess) -> Result<File, SessionError> {
        let flags = match access {
            FileAccess::Read => OFlags::RDONLY,
            FileAccess::Update => OFlags::RDWR,
            FileAccess::Create | FileAccess::Lock => OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
        };
        let file = fs::openat(
            &self.handle,
            name,
            flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o666),
        )
        .map(File::from)
        .map_err(|error| match error {
            Errno::LOOP => unsafe_path(),
            _ => SessionError::io(error.into()),
        })?;
        if !file.metadata().map_err(SessionError::io)?.is_file() {
            return Err(unsafe_path());
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    pub(crate) fn open_file(&self, name: &str, access: FileAccess) -> Result<File, SessionError> {
        let path = self.path.join(name);
        let map_io = |error: io::Error| {
            // Windows can report access denied while the previous lock is delete-pending.
            if cfg!(windows)
                && matches!(access, FileAccess::Lock)
                && error.raw_os_error() == Some(5)
            {
                return SessionError::new("session.already_exists", error.to_string());
            }
            SessionError::io(error)
        };
        check(&path, false, map_io)?;
        let mut options = File::options();
        match access {
            FileAccess::Read => options.read(true),
            FileAccess::Update => options.read(true).write(true),
            FileAccess::Create | FileAccess::Lock => options.write(true).create_new(true),
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(path).map_err(map_io)?;
        let metadata = file.metadata().map_err(SessionError::io)?;
        if redirected(&metadata) || !metadata.is_file() {
            return Err(unsafe_path());
        }
        Ok(file)
    }

    #[cfg(unix)]
    pub(crate) fn check_file(&self, name: &str) -> Result<(), SessionError> {
        match fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => Ok(()),
            Err(Errno::NOENT) => Ok(()),
            Ok(_) => Err(unsafe_path()),
            Err(error) => Err(SessionError::io(error.into())),
        }
    }

    #[cfg(not(unix))]
    pub(crate) fn check_file(&self, name: &str) -> Result<(), SessionError> {
        check(&self.path.join(name), false, SessionError::io).map(|_| ())
    }

    #[cfg(unix)]
    pub(crate) fn remove_lock(&self, name: &str, handle: File) {
        if let (Ok(held), Ok(current)) = (
            fs::fstat(&handle),
            fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW),
        ) && (held.st_dev, held.st_ino) == (current.st_dev, current.st_ino)
        {
            let _ = fs::unlinkat(&self.handle, name, AtFlags::empty());
        }
    }

    #[cfg(not(unix))]
    pub(crate) fn remove_lock(&self, name: &str, handle: File) {
        drop(handle);
        let _ = fs::remove_file(self.path.join(name));
    }

    #[cfg(unix)]
    pub(crate) fn sync(&self) -> io::Result<()> {
        self.handle.sync_all()
    }

    #[cfg(unix)]
    pub(crate) fn file_names(&self) -> Result<Vec<OsString>, SessionError> {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        fs::Dir::read_from(&self.handle)
            .map_err(|error| SessionError::io(error.into()))?
            .map(|entry| {
                entry
                    .map(|entry| OsStr::from_bytes(entry.file_name().to_bytes()).to_owned())
                    .map_err(|error| SessionError::io(error.into()))
            })
            .collect()
    }

    #[cfg(not(unix))]
    pub(crate) fn file_names(&self) -> Result<Vec<OsString>, SessionError> {
        fs::read_dir(&self.path)
            .map_err(SessionError::io)?
            .map(|entry| {
                entry
                    .map(|entry| entry.file_name())
                    .map_err(SessionError::io)
            })
            .collect()
    }
}

pub(crate) fn validate_id(id: &str) -> Result<(), SessionError> {
    if id.is_empty()
        || id.trim_end_matches([' ', '.']) != id
        || id
            .chars()
            .any(|ch| ch.is_control() || "/\\:*?\"<>|".contains(ch))
    {
        return Err(SessionError::new(
            "session.invalid_id",
            "Invalid session ID.",
        ));
    }
    let basename = id
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(basename.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            basename.strip_prefix(prefix).is_some_and(|suffix| {
                [
                    "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "¹", "²", "³",
                ]
                .contains(&suffix)
            })
        });
    if device {
        return Err(SessionError::new(
            "session.invalid_id",
            "Invalid session ID.",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check(
    path: &Path,
    directory: bool,
    map_io: impl FnOnce(io::Error) -> SessionError,
) -> Result<bool, SessionError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if !redirected(&metadata)
                && if directory {
                    metadata.is_dir()
                } else {
                    metadata.is_file()
                } =>
        {
            Ok(true)
        }
        Ok(_) => Err(unsafe_path()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(map_io(error)),
    }
}

#[cfg(not(unix))]
fn redirected(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn unsafe_path() -> SessionError {
    SessionError::new(
        "session.unsafe_path",
        "Session paths must use regular files and real directories.",
    )
}
