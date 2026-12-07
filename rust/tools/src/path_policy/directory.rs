use std::{
    fs::{File, Metadata},
    io::{self, ErrorKind, Read, Write},
    path::Path,
    sync::Arc,
};

#[cfg(unix)]
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
#[cfg(not(unix))]
use std::{fs, path::PathBuf};

use crate::{Result, path_policy::link_error};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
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

#[derive(PartialEq, Eq)]
pub struct EntryInfo {
    pub kind: Kind,
    pub(crate) bytes: u64,
    pub(crate) modified: chrono::DateTime<chrono::Utc>,
    #[cfg(any(unix, windows))]
    pub(crate) mode: Option<u32>,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
}

impl EntryInfo {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn modified(&self) -> chrono::DateTime<chrono::Utc> {
        self.modified
    }
    #[cfg(not(unix))]
    fn from_metadata(info: &Metadata) -> io::Result<Self> {
        let kind = metadata_kind(info);
        // Bun's Windows lstat uses libuv, which derives the same permission
        // bits for both file types from the read-only attribute.
        #[cfg(windows)]
        let mode = match kind {
            Kind::File => Some(0o100000),
            Kind::Directory => Some(0o040000),
            _ => None,
        }
        .map(|kind| {
            kind | if info.permissions().readonly() {
                0o444
            } else {
                0o666
            }
        });
        Ok(Self {
            kind,
            bytes: info.len(),
            modified: info.modified()?.into(),
            #[cfg(windows)]
            mode,
        })
    }

    pub fn mode(&self) -> Option<u32> {
        #[cfg(any(unix, windows))]
        return self.mode;
        #[cfg(not(any(unix, windows)))]
        None
    }

    pub(crate) fn from_asset(info: vesicle_harness::AssetMetadata) -> Self {
        Self {
            kind: if info.is_dir() {
                Kind::Directory
            } else {
                Kind::File
            },
            bytes: info.size,
            modified: info.modified.into(),
            #[cfg(any(unix, windows))]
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
pub struct Directory(Arc<Handle>);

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

    pub(crate) fn open_file(&self, name: &str, access: FileAccess, logical: &str) -> Result<File> {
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
                FileAccess::Stage(_) => OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            };
            File::from(sys(fs::openat(
                &self.0.file,
                name,
                flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::from_raw_mode(match access {
                    FileAccess::Stage(mode) => mode,
                    _ => 0o666,
                }),
            ))?)
        };
        #[cfg(not(unix))]
        let file = {
            let mut options = File::options();
            match access {
                FileAccess::Read => options.read(true),
                FileAccess::Append { create } => options.read(true).append(true).create(create),
                FileAccess::Stage(_mode) => options.write(true).create_new(true),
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

    pub fn read_regular(&self, name: &str) -> std::result::Result<File, String> {
        self.open_file(name, FileAccess::Read, name)
            .map_err(|error| error.0)
    }

    /// Read through a no-follow handle and verify that the entry stayed stable.
    pub fn read_stable_regular(
        &self,
        name: &str,
    ) -> std::result::Result<(Vec<u8>, EntryInfo), String> {
        let changed = || format!("{name} changed or is not a regular file.");
        let before = self
            .info(name)
            .map_err(|err| err.to_string())?
            .filter(|info| info.kind == Kind::File)
            .ok_or_else(changed)?;
        #[cfg(windows)]
        let mut file = {
            use std::os::windows::fs::OpenOptionsExt;
            // Deny write and delete sharing while checking and reading the entry.
            File::options()
                .read(true)
                .share_mode(0x0001)
                .custom_flags(OPEN_REPARSE_POINT)
                .open(self.0.path.join(name))
                .map_err(|err| err.to_string())?
        };
        #[cfg(not(windows))]
        let mut file = self.read_regular(name)?;
        let opened = file.metadata().map_err(|err| err.to_string())?;
        if metadata_kind(&opened) != Kind::File
            || opened.len() != before.bytes
            || opened.modified().ok() != Some(before.modified.into())
        {
            return Err(changed());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if before.identity != Some((opened.dev(), opened.ino())) {
                return Err(changed());
            }
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| err.to_string())?;
        if self.info(name).map_err(|err| err.to_string())?.as_ref() != Some(&before)
            || bytes.len() as u64 != before.bytes
        {
            return Err(changed());
        }
        Ok((bytes, before))
    }

    pub fn create_regular(&self, name: &str, content: &[u8]) -> std::result::Result<(), String> {
        let mut file = self
            .open_file(name, FileAccess::Stage(0o644), name)
            .map_err(|error| error.0)?;
        if let Err(error) = file.write_all(content).and_then(|()| file.sync_all()) {
            drop(file);
            let _ = self.remove(name, false);
            return Err(error.to_string());
        }
        self.sync().map_err(|error| error.to_string())
    }

    pub fn publish_new_regular(
        &self,
        name: &str,
        bytes: &[u8],
        mode: u32,
    ) -> std::result::Result<(), String> {
        crate::mutate::publish_new_regular(self.clone(), name, bytes, mode).map_err(|error| error.0)
    }

    pub fn stage_regular(
        &self,
        bytes: &[u8],
        mode: u32,
    ) -> std::result::Result<crate::guarded_fs::StagedRegular, String> {
        crate::mutate::Stage::prepared(self.clone(), bytes, Some(mode)).map_err(|err| err.0)
    }

    pub fn write_regular(
        &self,
        name: &str,
        bytes: &[u8],
        mode: Option<u32>,
    ) -> std::result::Result<(), String> {
        crate::mutate::replace_regular(self.clone(), name, bytes, mode, None)
            .map_err(|error| error.0)
    }

    pub fn replace_regular_if_unchanged(
        &self,
        name: &str,
        bytes: &[u8],
        mode: u32,
        expected: &EntryInfo,
    ) -> std::result::Result<(), String> {
        crate::mutate::replace_regular(self.clone(), name, bytes, Some(mode), Some(expected))
            .map_err(|error| error.0)
    }

    #[cfg(unix)]
    pub fn publish_backup(&self, name: &str, bytes: &[u8]) -> std::result::Result<(), String> {
        crate::mutate::publish_checkpoint_backup(self.clone(), name, bytes).map_err(|error| error.0)
    }

    #[cfg(windows)]
    pub fn make_file_writable(&self, name: &str) -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        if self.info(name)?.is_none_or(|info| {
            info.kind != Kind::File || info.mode().is_none_or(|mode| mode & 0o200 != 0)
        }) {
            return Ok(());
        }
        const FILE_ATTRIBUTES_ACCESS: u32 = 0x0180; // FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES
        let file = File::options()
            .access_mode(FILE_ATTRIBUTES_ACCESS)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(self.0.path.join(name))?;
        if metadata_kind(&file.metadata()?) != Kind::File {
            return Err(ErrorKind::InvalidData.into());
        }
        set_file_readonly(&file, false)
    }

    pub fn lock_file(&self, name: &str) -> std::result::Result<File, String> {
        let file = self
            .open_file(name, FileAccess::Append { create: true }, name)
            .map_err(|error| error.0)?;
        file.lock().map_err(|error| error.to_string())?;
        Ok(file)
    }

    pub fn try_lock_file(&self, name: &str) -> std::result::Result<File, String> {
        let file = self
            .open_file(name, FileAccess::Append { create: true }, name)
            .map_err(|error| error.0)?;
        file.try_lock().map_err(|error| error.to_string())?;
        Ok(file)
    }

    pub fn set_directory_mode(&self, name: &str, mode: u32) -> io::Result<()> {
        let child = self.child(name)?;
        #[cfg(unix)]
        {
            sys(fs::fchmod(
                &child.0.file,
                Mode::from_raw_mode(mode & 0o7777),
            ))?;
            child.sync()?;
        }
        #[cfg(windows)]
        {
            let mut permissions = child.0._file.metadata()?.permissions();
            permissions.set_readonly(mode & 0o200 == 0);
            fs::set_permissions(&child.0.path, permissions)?;
        }
        #[cfg(not(any(unix, windows)))]
        let _ = (child, mode);
        Ok(())
    }

    pub fn create(&self, name: &str) -> io::Result<()> {
        self.create_with_mode(name, 0o777)
    }

    pub fn create_with_mode(&self, name: &str, mode: u32) -> io::Result<()> {
        #[cfg(unix)]
        return sys(fs::mkdirat(&self.0.file, name, Mode::from_raw_mode(mode)));
        #[cfg(not(unix))]
        {
            let _ = mode;
            fs::create_dir(self.0.path.join(name))
        }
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

    pub(crate) fn link(&self, name: &str, dest: &Self, target: &str) -> io::Result<()> {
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

    pub(crate) fn rename(
        &self,
        name: &str,
        dest: &Self,
        target: &str,
        replace: bool,
    ) -> io::Result<()> {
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

    pub(crate) fn same_entry(&self, name: &str, dest: &Self, target: &str) -> io::Result<bool> {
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
    Stage(u32),
}

#[cfg(unix)]
fn sys<T>(result: rustix::io::Result<T>) -> io::Result<T> {
    result.map_err(io::Error::from)
}

#[cfg(windows)]
pub(crate) fn set_file_readonly(file: &File, readonly: bool) -> io::Result<()> {
    let mut permissions = file.metadata()?.permissions();
    if permissions.readonly() != readonly {
        permissions.set_readonly(readonly);
        file.set_permissions(permissions)?;
    }
    Ok(())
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
