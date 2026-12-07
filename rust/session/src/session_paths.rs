use std::{
    ffi::OsString,
    fs::{File, Metadata},
    io,
    path::Path,
};

#[cfg(not(unix))]
use std::{fs, path::PathBuf};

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
    Stage,
}

pub(crate) struct Directory {
    #[cfg(unix)]
    handle: File,
    #[cfg(not(unix))]
    path: PathBuf,
    #[cfg(windows)]
    _handles: Vec<File>,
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
        #[cfg(windows)]
        let mut handles = vec![hold_directory(&root)?];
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
            #[cfg(windows)]
            handles.push(hold_directory(&path)?);
            if !fs::canonicalize(&path)
                .map_err(SessionError::io)?
                .starts_with(&root)
            {
                return Err(unsafe_path());
            }
        }
        Ok(Self {
            path,
            #[cfg(windows)]
            _handles: handles,
        })
    }

    #[cfg(unix)]
    pub(crate) fn open_file(&self, name: &str, access: FileAccess) -> Result<File, SessionError> {
        let flags = match access {
            FileAccess::Read => OFlags::RDONLY,
            FileAccess::Update => OFlags::RDWR,
            FileAccess::Create | FileAccess::Lock | FileAccess::Stage => {
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL
            }
        };
        let file = fs::openat(
            &self.handle,
            name,
            flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::from_raw_mode(if matches!(access, FileAccess::Stage) {
                0o600
            } else {
                0o666
            }),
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
            if cfg!(windows)
                && matches!(access, FileAccess::Lock)
                && error.kind() == io::ErrorKind::PermissionDenied
            {
                return SessionError::new("session.permission_denied", error.to_string());
            }
            SessionError::io(error)
        };
        if check(&path, false, map_io)? && matches!(access, FileAccess::Lock) {
            return Err(SessionError::new(
                "session.already_exists",
                "Session lock already exists.",
            ));
        }
        let mut options = File::options();
        match access {
            FileAccess::Read => options.read(true),
            FileAccess::Update => options.read(true).write(true),
            FileAccess::Create | FileAccess::Lock | FileAccess::Stage => {
                options.write(true).create_new(true)
            }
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

    pub(crate) fn check_file(&self, name: &str) -> Result<(), SessionError> {
        self.file_exists(name).map(|_| ())
    }

    #[cfg(unix)]
    pub(crate) fn file_exists(&self, name: &str) -> Result<bool, SessionError> {
        match fs::statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Ok(_) => Err(unsafe_path()),
            Err(error) => Err(SessionError::io(error.into())),
        }
    }

    #[cfg(not(unix))]
    pub(crate) fn file_exists(&self, name: &str) -> Result<bool, SessionError> {
        check(&self.path.join(name), false, SessionError::io)
    }

    #[cfg(unix)]
    pub(crate) fn archive(&self, create: bool) -> Result<Self, SessionError> {
        if create {
            match fs::mkdirat(&self.handle, "archive", Mode::from_raw_mode(0o777)) {
                Ok(()) => self.sync().map_err(SessionError::io)?,
                Err(Errno::EXIST) => {}
                Err(error) => return Err(SessionError::io(error.into())),
            }
        }
        let handle = fs::openat(
            &self.handle,
            "archive",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| match error {
            Errno::LOOP | Errno::NOTDIR => unsafe_path(),
            _ => SessionError::io(error.into()),
        })?;
        Ok(Self {
            handle: File::from(handle),
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn archive(&self, create: bool) -> Result<Self, SessionError> {
        let path = self.path.join("archive");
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
                "Archive directory does not exist.",
            ));
        }
        Ok(Self {
            #[cfg(windows)]
            _handles: vec![hold_directory(&path)?],
            path,
        })
    }

    pub(crate) fn publish(&self, stage: &str, destination: &str) -> Result<(), SessionError> {
        #[cfg(unix)]
        let result = fs::linkat(
            &self.handle,
            stage,
            &self.handle,
            destination,
            AtFlags::empty(),
        )
        .map_err(io::Error::from);
        #[cfg(not(unix))]
        let result = fs::hard_link(self.path.join(stage), self.path.join(destination));
        result.map_err(SessionError::io)
    }

    pub(crate) fn replace(&self, stage: &str, destination: &str) -> Result<(), SessionError> {
        self.check_file(destination)?;
        #[cfg(unix)]
        let result =
            fs::renameat(&self.handle, stage, &self.handle, destination).map_err(io::Error::from);
        #[cfg(not(unix))]
        let result = fs::rename(self.path.join(stage), self.path.join(destination));
        result.map_err(SessionError::io)
    }

    pub(crate) fn remove(&self, name: &str) -> Result<(), SessionError> {
        #[cfg(unix)]
        let result = fs::unlinkat(&self.handle, name, AtFlags::empty()).map_err(io::Error::from);
        #[cfg(not(unix))]
        let result = fs::remove_file(self.path.join(name));
        result.map_err(SessionError::io)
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

    pub(crate) fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        return self.handle.sync_all();
        #[cfg(not(unix))]
        Ok(())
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

#[cfg(windows)]
fn hold_directory(path: &Path) -> Result<File, SessionError> {
    use std::os::windows::fs::OpenOptionsExt;

    const OPEN_DIRECTORY_AND_REPARSE_POINT: u32 = 0x0220_0000;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_SHARE_READ: u32 = 0x0001;
    const FILE_SHARE_WRITE: u32 = 0x0002;
    // List access makes the handle participate in sharing checks. Omit delete
    // sharing so the directory cannot be renamed or removed while held.
    let handle = File::options()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(OPEN_DIRECTORY_AND_REPARSE_POINT)
        .open(path)
        .map_err(SessionError::io)?;
    let metadata = handle.metadata().map_err(SessionError::io)?;
    if redirected(&metadata) || !metadata.is_dir() {
        return Err(unsafe_path());
    }
    Ok(handle)
}

pub(crate) fn redirected(metadata: &Metadata) -> bool {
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

/// A same-directory temporary file. Dropping an unpublished stage removes it.
pub(crate) struct StagedFile<'a> {
    directory: &'a Directory,
    name: String,
}

impl<'a> StagedFile<'a> {
    pub(crate) fn write(directory: &'a Directory, chunks: &[&[u8]]) -> Result<Self, SessionError> {
        use io::Write;

        let name = format!(".migration-{}.tmp", crate::append_store::new_uuid()?);
        let mut file = directory.open_file(&name, FileAccess::Stage)?;
        let staged = Self { directory, name };
        let result = chunks
            .iter()
            .try_for_each(|chunk| file.write_all(chunk))
            .and_then(|()| file.sync_all());
        drop(file);
        result.map_err(SessionError::io)?;
        Ok(staged)
    }

    pub(crate) fn publish(&self, destination: &str) -> Result<(), SessionError> {
        self.directory.publish(&self.name, destination)
    }

    pub(crate) fn replace(self, destination: &str) -> Result<(), SessionError> {
        let target = self.directory.open_file(destination, FileAccess::Update)?;
        #[cfg(unix)]
        self.directory
            .open_file(&self.name, FileAccess::Update)?
            .set_permissions(target.metadata().map_err(SessionError::io)?.permissions())
            .map_err(SessionError::io)?;
        drop(target);
        self.directory.replace(&self.name, destination)?;
        self.directory
            .sync()
            .map_err(SessionError::commit_uncertain)
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        let _ = self.directory.remove(&self.name);
    }
}
