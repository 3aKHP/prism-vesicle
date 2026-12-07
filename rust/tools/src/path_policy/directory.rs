use std::{
    fs::{File, Metadata},
    io::{self, ErrorKind},
    path::Path,
    sync::Arc,
};

#[cfg(unix)]
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
#[cfg(not(unix))]
use std::{fs, path::PathBuf};

use crate::{Result, path_policy::link_error};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Directory,
    Symlink,
    Other,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Symlink => "symlink",
            Self::Other => "other",
        }
    }
}

pub(crate) struct EntryInfo {
    pub kind: Kind,
    pub bytes: u64,
    pub modified: chrono::DateTime<chrono::Utc>,
    #[cfg(unix)]
    pub mode: Option<u32>,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
}

impl EntryInfo {
    #[cfg(not(unix))]
    fn from_metadata(info: &Metadata) -> io::Result<Self> {
        Ok(Self {
            kind: metadata_kind(info),
            bytes: info.len(),
            modified: info.modified()?.into(),
        })
    }

    pub fn from_asset(info: vesicle_harness::AssetMetadata) -> Self {
        Self {
            kind: if info.is_dir() {
                Kind::Directory
            } else {
                Kind::File
            },
            bytes: info.size,
            modified: info.modified.into(),
            #[cfg(unix)]
            mode: None,
            #[cfg(unix)]
            identity: None,
        }
    }

    #[cfg(unix)]
    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by Unix target.
    fn from_stat(info: fs::Stat) -> io::Result<Self> {
        let kind = match FileType::from_raw_mode(info.st_mode) {
            FileType::RegularFile => Kind::File,
            FileType::Directory => Kind::Directory,
            FileType::Symlink => Kind::Symlink,
            _ => Kind::Other,
        };
        Ok(Self {
            kind,
            bytes: info.st_size as u64,
            modified: chrono::DateTime::from_timestamp(info.st_mtime as _, info.st_mtime_nsec as _)
                .ok_or(ErrorKind::InvalidData)?,
            mode: Some(info.st_mode),
            identity: Some((info.st_dev as _, info.st_ino as _)),
        })
    }
}

fn metadata_kind(info: &Metadata) -> Kind {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if info.file_attributes() & 0x400 != 0 {
            return Kind::Symlink;
        }
    }
    if info.file_type().is_symlink() {
        Kind::Symlink
    } else if info.is_dir() {
        Kind::Directory
    } else if info.is_file() {
        Kind::File
    } else {
        Kind::Other
    }
}

pub(crate) fn real_directory(info: &Metadata) -> bool {
    metadata_kind(info) == Kind::Directory
}

#[derive(Clone)]
pub(crate) struct Directory(Arc<Handle>);

struct Handle {
    #[cfg(unix)]
    file: File,
    #[cfg(windows)]
    _file: File,
    #[cfg(not(unix))]
    path: PathBuf,
    #[cfg(windows)]
    _parent: Option<Directory>,
}

#[cfg(unix)]
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

impl Directory {
    pub fn open(root: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        let handle = Handle {
            file: sys(fs::open(root, DIRECTORY_FLAGS, Mode::empty()))?.into(),
        };
        #[cfg(windows)]
        let handle = Handle {
            _file: hold_directory(root)?,
            path: root.to_owned(),
            _parent: None,
        };
        #[cfg(not(any(unix, windows)))]
        let handle = Handle {
            path: root.to_owned(),
        };
        Ok(Self(Arc::new(handle)))
    }

    pub fn child(&self, name: &str) -> io::Result<Self> {
        #[cfg(unix)]
        let handle = Handle {
            file: sys(fs::openat(
                &self.0.file,
                name,
                DIRECTORY_FLAGS,
                Mode::empty(),
            ))?
            .into(),
        };
        #[cfg(windows)]
        let handle = {
            let path = self.0.path.join(name);
            Handle {
                _file: hold_directory(&path)?,
                path,
                _parent: Some(self.clone()),
            }
        };
        #[cfg(not(any(unix, windows)))]
        let handle = Handle {
            path: self.0.path.join(name),
        };
        Ok(Self(Arc::new(handle)))
    }

    pub fn info(&self, name: &str) -> io::Result<Option<EntryInfo>> {
        #[cfg(unix)]
        let result = sys(fs::statat(&self.0.file, name, AtFlags::SYMLINK_NOFOLLOW))
            .and_then(EntryInfo::from_stat);
        #[cfg(not(unix))]
        let result = fs::symlink_metadata(self.0.path.join(name))
            .and_then(|info| EntryInfo::from_metadata(&info));
        match result {
            Ok(info) => Ok(Some(info)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn names(&self) -> io::Result<Vec<String>> {
        #[cfg(unix)]
        {
            let mut names = Vec::new();
            for entry in sys(fs::Dir::read_from(&self.0.file))? {
                let entry = sys(entry)?;
                let name = entry.file_name().to_str().map_err(io::Error::other)?;
                if !matches!(name, "." | "..") {
                    names.push(name.to_owned());
                }
            }
            Ok(names)
        }
        #[cfg(not(unix))]
        fs::read_dir(&self.0.path)?
            .map(|entry| {
                entry?
                    .file_name()
                    .into_string()
                    .map_err(|_| io::Error::from(ErrorKind::InvalidData))
            })
            .collect()
    }

    pub fn open_file(&self, name: &str, access: FileAccess, logical: &str) -> Result<File> {
        #[cfg(unix)]
        let file = {
            let flags = match access {
                FileAccess::Read => OFlags::RDONLY,
                FileAccess::Append { create } => {
                    OFlags::RDWR
                        | OFlags::APPEND
                        | if create {
                            OFlags::CREATE
                        } else {
                            OFlags::empty()
                        }
                }
                FileAccess::Stage => OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            };
            File::from(sys(fs::openat(
                &self.0.file,
                name,
                flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::from_raw_mode(if matches!(access, FileAccess::Stage) {
                    0o600
                } else {
                    0o666
                }),
            ))?)
        };
        #[cfg(not(unix))]
        let file = {
            let mut options = File::options();
            match access {
                FileAccess::Read => options.read(true),
                FileAccess::Append { create } => options.read(true).append(true).create(create),
                FileAccess::Stage => options.write(true).create_new(true),
            };
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(OPEN_REPARSE_POINT);
            }
            options.open(self.0.path.join(name))?
        };
        match metadata_kind(&file.metadata()?) {
            Kind::File => Ok(file),
            Kind::Symlink => Err(link_error(logical)),
            _ => Err("Path must be a file.".into()),
        }
    }

    pub fn create(&self, name: &str) -> io::Result<()> {
        #[cfg(unix)]
        return sys(fs::mkdirat(&self.0.file, name, Mode::from_raw_mode(0o777)));
        #[cfg(not(unix))]
        fs::create_dir(self.0.path.join(name))
    }

    pub fn remove(&self, name: &str, directory: bool) -> io::Result<()> {
        #[cfg(unix)]
        return sys(fs::unlinkat(
            &self.0.file,
            name,
            if directory {
                AtFlags::REMOVEDIR
            } else {
                AtFlags::empty()
            },
        ));
        #[cfg(not(unix))]
        if directory {
            fs::remove_dir(self.0.path.join(name))
        } else {
            fs::remove_file(self.0.path.join(name))
        }
    }

    pub fn link(&self, name: &str, dest: &Self, target: &str) -> io::Result<()> {
        #[cfg(unix)]
        return sys(fs::linkat(
            &self.0.file,
            name,
            &dest.0.file,
            target,
            AtFlags::empty(),
        ));
        #[cfg(not(unix))]
        fs::hard_link(self.0.path.join(name), dest.0.path.join(target))
    }

    pub fn rename(&self, name: &str, dest: &Self, target: &str, replace: bool) -> io::Result<()> {
        #[cfg(unix)]
        {
            if !replace {
                #[cfg(any(
                    target_os = "linux",
                    target_os = "android",
                    target_vendor = "apple",
                    target_os = "redox"
                ))]
                return sys(fs::renameat_with(
                    &self.0.file,
                    name,
                    &dest.0.file,
                    target,
                    fs::RenameFlags::NOREPLACE,
                ));
                #[cfg(not(any(
                    target_os = "linux",
                    target_os = "android",
                    target_vendor = "apple",
                    target_os = "redox"
                )))]
                if dest.info(target)?.is_some() {
                    return Err(ErrorKind::AlreadyExists.into());
                }
            }
            sys(fs::renameat(&self.0.file, name, &dest.0.file, target))
        }
        #[cfg(not(unix))]
        {
            // Windows cannot replace an existing destination with a directory.
            if !replace && dest.info(target)?.is_some() {
                return Err(ErrorKind::AlreadyExists.into());
            }
            fs::rename(self.0.path.join(name), dest.0.path.join(target))
        }
    }

    pub fn same_entry(&self, name: &str, dest: &Self, target: &str) -> io::Result<bool> {
        #[cfg(unix)]
        return Ok(self
            .info(name)?
            .zip(dest.info(target)?)
            .is_some_and(|(source, dest)| source.identity == dest.identity));
        #[cfg(not(unix))]
        Ok(self.0.path.join(name).canonicalize()? == dest.0.path.join(target).canonicalize()?)
    }

    pub fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        return self.0.file.sync_all();
        #[cfg(not(unix))]
        Ok(())
    }
}

pub(crate) enum FileAccess {
    Read,
    Append { create: bool },
    Stage,
}

#[cfg(unix)]
fn sys<T>(result: rustix::io::Result<T>) -> io::Result<T> {
    result.map_err(io::Error::from)
}

#[cfg(windows)]
const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[cfg(windows)]
fn hold_directory(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_SHARE_READ_WRITE: u32 = 0x0003;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let handle = File::options()
        .access_mode(FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ_WRITE)
        .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
        .open(path)?;
    if !real_directory(&handle.metadata()?) {
        return Err(ErrorKind::NotADirectory.into());
    }
    Ok(handle)
}
