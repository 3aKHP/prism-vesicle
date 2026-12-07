use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::SessionError;

pub(crate) fn directory(root: &Path, create: bool) -> Result<PathBuf, SessionError> {
    let root = fs::canonicalize(root).map_err(SessionError::io)?;
    let mut path = root.clone();
    for segment in [".vesicle", "sessions"] {
        path.push(segment);
        if create {
            match fs::create_dir(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(SessionError::io(error)),
            }
        }
        check(&path, true)?.ok_or_else(|| {
            SessionError::new("session.not_found", "Session directory does not exist.")
        })?;
        if !fs::canonicalize(&path)
            .map_err(SessionError::io)?
            .starts_with(&root)
        {
            return Err(unsafe_path());
        }
    }
    Ok(path)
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

pub(crate) fn file(directory: &Path, id: &str) -> PathBuf {
    directory.join(format!("{id}.jsonl"))
}

pub(crate) fn check(path: &Path, directory: bool) -> Result<Option<Metadata>, SessionError> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if !redirected(&metadata)
                && if directory {
                    metadata.is_dir()
                } else {
                    metadata.is_file()
                } =>
        {
            Ok(Some(metadata))
        }
        Ok(_) => Err(unsafe_path()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SessionError::io(error)),
    }
}

pub(crate) fn open_file(path: &Path, options: &mut OpenOptions) -> Result<File, SessionError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        check(path, false)?;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|error| {
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return unsafe_path();
        }
        SessionError::io(error)
    })?;
    let metadata = file.metadata().map_err(SessionError::io)?;
    if redirected(&metadata) || !metadata.is_file() {
        return Err(unsafe_path());
    }
    Ok(file)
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

pub(crate) fn unsafe_path() -> SessionError {
    SessionError::new(
        "session.unsafe_path",
        "Session paths must use regular files and real directories.",
    )
}
