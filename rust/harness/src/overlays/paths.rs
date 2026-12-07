use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::Path,
    time::SystemTime,
};

#[cfg(unix)]
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
#[cfg(not(unix))]
use std::{fs, path::PathBuf};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Directory,
    File,
}

pub struct AssetMetadata {
    kind: Kind,
    pub size: u64,
    pub modified: SystemTime,
}

impl AssetMetadata {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Directory
    }

    pub fn is_file(&self) -> bool {
        self.kind == Kind::File
    }
}

pub(super) struct LayerEntry {
    parent: Directory,
    name: String,
    pub info: AssetMetadata,
}

impl LayerEntry {
    pub fn read(&self, limit: usize) -> Result<Vec<u8>, &'static str> {
        if !self.info.is_file() {
            return Err("harness.asset_is_directory");
        }
        if self.info.size > limit as u64 {
            return Err("harness.inventory_limit");
        }
        let file = self.parent.open(&self.name, false)?;
        let opened = file.metadata().map_err(|_| "harness.read_failed")?;
        crate::require_direct_entry(&opened)?;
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
        if self
            .parent
            .info(&self.name)?
            .is_none_or(|current| !current.is_file() || current.size != bytes.len() as u64)
        {
            return Err("harness.asset_changed");
        }
        Ok(bytes)
    }

    pub fn kind(&self) -> Kind {
        self.info.kind
    }

    pub fn directory(self) -> Result<Directory, &'static str> {
        self.parent.child(&self.name)
    }
}

pub(super) fn lookup(root: &Path, relative: &str) -> Result<Option<LayerEntry>, &'static str> {
    let Some(mut parent) = Directory::open_root(root.parent().ok_or("harness.invalid_path")?)?
    else {
        return Ok(None);
    };
    let root_name = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("harness.invalid_path")?;
    let mut parts = std::iter::once(root_name)
        .chain(relative.split('/').filter(|part| !part.is_empty()))
        .peekable();
    while let Some(part) = parts.next() {
        let Some(info) = parent.info(part)? else {
            return Ok(None);
        };
        if parts.peek().is_none() {
            return Ok(Some(LayerEntry {
                parent,
                name: part.to_owned(),
                info,
            }));
        }
        if !info.is_dir() {
            return Err("harness.asset_shadowed");
        }
        parent = parent.child(part)?;
    }
    unreachable!("lookup starts at a layer root");
}

pub(super) struct Directory {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    path: PathBuf,
    #[cfg(windows)]
    pins: Vec<File>,
}

impl Directory {
    fn open_root(root: &Path) -> Result<Option<Self>, &'static str> {
        let canonical = match root.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("harness.path_unavailable"),
        };
        #[cfg(unix)]
        let directory = Self {
            file: fs::open(canonical, directory_flags(), Mode::empty())
                .map(File::from)
                .map_err(unix_path_error)?,
        };
        #[cfg(windows)]
        let directory = Self {
            pins: vec![windows_open(&canonical, true)?],
            path: canonical,
        };
        #[cfg(not(any(unix, windows)))]
        let directory = Self { path: canonical };
        Ok(Some(directory))
    }

    fn open(&self, name: &str, directory: bool) -> Result<File, &'static str> {
        #[cfg(unix)]
        {
            let flags = if directory {
                directory_flags()
            } else {
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC
            };
            fs::openat(&self.file, name, flags, Mode::empty())
                .map(File::from)
                .map_err(unix_path_error)
        }
        #[cfg(windows)]
        return windows_open(&self.path.join(name), directory);
        #[cfg(not(any(unix, windows)))]
        {
            let _ = directory;
            File::open(self.path.join(name)).map_err(|_| "harness.read_failed")
        }
    }

    fn child(self, name: &str) -> Result<Self, &'static str> {
        #[cfg(unix)]
        return Ok(Self {
            file: self.open(name, true)?,
        });
        #[cfg(not(unix))]
        {
            let mut child = self;
            #[cfg(windows)]
            child.pins.push(child.open(name, true)?);
            child.path.push(name);
            Ok(child)
        }
    }

    pub fn info(&self, name: &str) -> Result<Option<AssetMetadata>, &'static str> {
        #[cfg(unix)]
        {
            use std::time::{Duration, UNIX_EPOCH};
            let info = match fs::statat(&self.file, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(info) => info,
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(error) => return Err(unix_path_error(error)),
            };
            let kind = match FileType::from_raw_mode(info.st_mode) {
                FileType::Directory => Kind::Directory,
                FileType::RegularFile => Kind::File,
                FileType::Symlink => return Err("harness.redirected_entry"),
                _ => return Err("harness.regular_file_required"),
            };
            #[allow(clippy::unnecessary_cast)] // Stat field widths vary by Unix target.
            let seconds = info.st_mtime as i64;
            let whole = Duration::from_secs(seconds.unsigned_abs());
            let epoch = if seconds < 0 {
                UNIX_EPOCH - whole
            } else {
                UNIX_EPOCH + whole
            };
            let modified = epoch + Duration::from_nanos(info.st_mtime_nsec as u64);
            Ok(Some(AssetMetadata {
                kind,
                size: info.st_size as u64,
                modified,
            }))
        }
        #[cfg(not(unix))]
        {
            let info = match fs::symlink_metadata(self.path.join(name)) {
                Ok(info) => info,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err("harness.path_unavailable"),
            };
            crate::require_direct_entry(&info)?;
            let kind = if info.is_dir() {
                Kind::Directory
            } else if info.is_file() {
                Kind::File
            } else {
                return Err("harness.regular_file_required");
            };
            Ok(Some(AssetMetadata {
                kind,
                size: info.len(),
                modified: info.modified().map_err(|_| "harness.path_unavailable")?,
            }))
        }
    }

    pub fn names(&self) -> Result<Vec<String>, &'static str> {
        #[cfg(unix)]
        {
            let mut names = Vec::new();
            for entry in fs::Dir::read_from(&self.file).map_err(unix_path_error)? {
                let entry = entry.map_err(unix_path_error)?;
                let name = entry
                    .file_name()
                    .to_str()
                    .map_err(|_| "harness.invalid_path")?;
                if !matches!(name, "." | "..") {
                    names.push(name.to_owned());
                }
            }
            Ok(names)
        }
        #[cfg(not(unix))]
        fs::read_dir(&self.path)
            .map_err(|_| "harness.inventory_unavailable")?
            .map(|entry| {
                entry
                    .map_err(|_| "harness.inventory_unavailable")?
                    .file_name()
                    .into_string()
                    .map_err(|_| "harness.invalid_path")
            })
            .collect()
    }
}

#[cfg(unix)]
fn directory_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

#[cfg(unix)]
fn unix_path_error(error: rustix::io::Errno) -> &'static str {
    match error {
        rustix::io::Errno::LOOP => "harness.redirected_entry",
        _ => "harness.path_unavailable",
    }
}

#[cfg(windows)]
fn windows_open(path: &Path, directory: bool) -> Result<File, &'static str> {
    use std::os::windows::fs::OpenOptionsExt;
    const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_SHARE_READ_WRITE: u32 = 0x0003;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    let mut options = File::options();
    if directory {
        options
            .access_mode(FILE_LIST_DIRECTORY)
            .share_mode(FILE_SHARE_READ_WRITE)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT);
    } else {
        options.read(true).custom_flags(OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|_| "harness.path_unavailable")?;
    if directory {
        let info = file.metadata().map_err(|_| "harness.path_unavailable")?;
        crate::require_direct_entry(&info)?;
        if !info.is_dir() {
            return Err("harness.directory_required");
        }
    }
    Ok(file)
}
