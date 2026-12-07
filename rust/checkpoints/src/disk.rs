use std::{
    fs::File,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
#[cfg(not(unix))]
use std::io::Write;
#[cfg(not(unix))]
use tempfile::NamedTempFile;
use vesicle_session::{SessionError, is_checkpoint_hash};
use vesicle_tools::{
    guarded_fs::{Directory, EntryInfo, Kind, valid_native_component},
    roots::{PROJECT_CONTENT_ROOTS, is_writable_project_path},
};

use crate::{error, io};

type Result<T> = std::result::Result<T, SessionError>;

fn filesystem(message: String) -> SessionError {
    error("checkpoint.io_failed", message)
}

fn unsafe_path(path: &str) -> SessionError {
    error(
        "checkpoint.unsafe_path",
        format!("Checkpoint path contains a link, reparse point or special file: {path}"),
    )
}

pub(crate) struct Disk {
    root: PathBuf,
    directory: Directory,
}

impl Disk {
    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize().map_err(io)?;
        let directory = Directory::open(&root).map_err(io)?;
        Ok(Self { root, directory })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn lock(&self) -> Result<File> {
        self.storage_dir(&[".vesicle"], true)?
            .lock_file("file-history.lock")
            .map_err(filesystem)
    }

    fn storage_dir(&self, parts: &[&str], create: bool) -> Result<Directory> {
        let mut parent = self.directory.clone();
        for part in parts {
            if create && parent.info(part).map_err(io)?.is_none() {
                create_child(&parent, part)?;
            }
            parent = parent.child(part).map_err(io)?;
        }
        Ok(parent)
    }

    fn backups(&self, session: &str, create: bool) -> Result<Directory> {
        if !valid_native_component(session) {
            return Err(error(
                "checkpoint.unsafe_path",
                "Invalid backup directory name.",
            ));
        }
        self.storage_dir(&[".vesicle", "file-history", session, "backups"], create)
    }

    pub fn save_backup(&self, session: &str, bytes: &[u8]) -> Result<String> {
        let hash = digest(bytes);
        let directory = self.backups(session, true)?;
        if directory.info(&hash).map_err(io)?.is_none() {
            #[cfg(unix)]
            directory.publish_backup(&hash, bytes).map_err(filesystem)?;
            #[cfg(not(unix))]
            self.publish_backup(session, &hash, bytes)?;
        }
        if read_file(&directory, &hash)? != bytes {
            return Err(error(
                "checkpoint.invalid_backup",
                format!("Checkpoint backup {hash} contains unexpected bytes."),
            ));
        }
        // A concurrent publisher may have linked the file before syncing the directory.
        directory.sync().map_err(io)?;
        Ok(hash)
    }

    #[cfg(not(unix))]
    fn publish_backup(&self, session: &str, hash: &str, bytes: &[u8]) -> Result<()> {
        // The caller holds the checked backups directory and its parents open.
        let path = self
            .root
            .join(".vesicle")
            .join("file-history")
            .join(session)
            .join("backups");
        let mut stage = NamedTempFile::new_in(&path).map_err(io)?;
        stage.write_all(bytes).map_err(io)?;
        stage.as_file().sync_all().map_err(io)?;
        match stage.persist_noclobber(path.join(hash)) {
            Ok(_) => Ok(()),
            Err(failure) if failure.error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(failure) => Err(io(failure.error)),
        }
    }

    pub fn read_backup(&self, session: &str, hash: &str) -> Result<Vec<u8>> {
        if !is_checkpoint_hash(hash) {
            return Err(error(
                "checkpoint.invalid_backup",
                "Invalid checkpoint backup name.",
            ));
        }
        let directory = self.backups(session, false)?;
        let content = read_file(&directory, hash)?;
        if digest(&content) != hash {
            return Err(error(
                "checkpoint.invalid_backup",
                format!("Checkpoint backup {hash} failed content verification."),
            ));
        }
        Ok(content)
    }

    /// Resolve the parent component by component. A missing or regular-file
    /// ancestor means the requested descendant is absent.
    fn locate(&self, path: &str, create: bool) -> Result<Option<(Directory, Option<EntryInfo>)>> {
        if !is_writable_project_path(path) {
            return Err(error(
                "checkpoint.unsafe_path",
                format!("Invalid checkpoint path: {path}"),
            ));
        }
        let mut parent = self.directory.clone();
        let mut components = path.split('/').peekable();
        while let Some(name) = components.next() {
            let info = parent.info(name).map_err(io)?;
            if components.peek().is_none() {
                return Ok(Some((parent, info)));
            }
            match info.map(|info| info.kind) {
                Some(Kind::Directory) => {}
                None if create => create_child(&parent, name)?,
                None | Some(Kind::File) if !create => return Ok(None),
                _ => return Err(unsafe_path(path)),
            }
            parent = parent.child(name).map_err(io)?;
        }
        unreachable!("validated nonempty path")
    }

    pub fn stat(&self, path: &str) -> Result<Option<EntryInfo>> {
        let info = self.locate(path, false)?.and_then(|(_, info)| info);
        if info
            .as_ref()
            .is_some_and(|info| matches!(info.kind, Kind::Symlink | Kind::Other))
        {
            return Err(unsafe_path(path));
        }
        Ok(info)
    }

    pub fn content(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some((parent, Some(info))) = self.locate(path, false)? else {
            return Ok(None);
        };
        match info.kind {
            Kind::File => Ok(Some(read_file(&parent, basename(path))?)),
            Kind::Directory => Ok(None),
            _ => Err(unsafe_path(path)),
        }
    }

    pub fn remove(&self, path: &str) -> Result<()> {
        let Some((parent, Some(info))) = self.locate(path, false)? else {
            return Ok(());
        };
        let name = basename(path);
        match info.kind {
            Kind::File => remove_child(&parent, name, false),
            Kind::Directory => {
                // Check the entire subtree before unlinking any of its nodes.
                let mut entries = Vec::new();
                walk(&parent, name, path, &mut |logical, info| {
                    if matches!(info.kind, Kind::Symlink | Kind::Other) {
                        return Err(unsafe_path(logical));
                    }
                    entries.push(logical.to_owned());
                    Ok(())
                })?;
                for entry in entries.iter().rev() {
                    let Some((directory, Some(info))) = self.locate(entry, false)? else {
                        continue;
                    };
                    match info.kind {
                        Kind::File => remove_child(&directory, basename(entry), false)?,
                        Kind::Directory => remove_child(&directory, basename(entry), true)?,
                        _ => return Err(unsafe_path(entry)),
                    }
                }
                Ok(())
            }
            _ => Err(unsafe_path(path)),
        }
    }

    pub fn directory(&self, path: &str, mode: Option<u32>) -> Result<()> {
        let (parent, info) = self.locate(path, true)?.expect("parent created");
        let name = basename(path);
        match info.map(|info| info.kind) {
            Some(Kind::Directory) => {}
            Some(Kind::File) => {
                remove_child(&parent, name, false)?;
                create_child(&parent, name)?;
            }
            None => create_child(&parent, name)?,
            _ => return Err(unsafe_path(path)),
        }
        if let Some(mode) = mode {
            parent.set_directory_mode(name, mode).map_err(io)?;
        }
        Ok(())
    }

    pub fn write(&self, path: &str, content: &[u8], mode: Option<u32>) -> Result<()> {
        let (parent, info) = self.locate(path, true)?.expect("parent created");
        if info.is_some_and(|info| info.kind == Kind::Directory) {
            self.remove(path)?;
        }
        parent
            .write_regular(basename(path), content, mode)
            .map_err(filesystem)
    }

    pub fn walk_content(
        &self,
        mut visit: impl FnMut(&str, &EntryInfo) -> Result<()>,
    ) -> Result<()> {
        for root in PROJECT_CONTENT_ROOTS {
            walk(&self.directory, root, root, &mut visit)?;
        }
        Ok(())
    }

    pub fn walk_path(
        &self,
        path: &str,
        mut visit: impl FnMut(&str, &EntryInfo) -> Result<()>,
    ) -> Result<()> {
        if let Some((parent, _)) = self.locate(path, false)? {
            walk(&parent, basename(path), path, &mut visit)?;
        }
        Ok(())
    }
}

fn create_child(parent: &Directory, name: &str) -> Result<()> {
    match parent.create(name) {
        Ok(()) => parent.sync().map_err(io),
        Err(failure) if failure.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(failure) => Err(io(failure)),
    }
}

fn remove_child(parent: &Directory, name: &str, directory: bool) -> Result<()> {
    #[cfg(windows)]
    if !directory {
        parent.make_file_writable(name).map_err(io)?;
    }
    parent.remove(name, directory).map_err(io)?;
    parent.sync().map_err(io)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().expect("validated path")
}

fn read_file(parent: &Directory, name: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    parent
        .read_regular(name)
        .map_err(filesystem)?
        .read_to_end(&mut bytes)
        .map_err(io)?;
    Ok(bytes)
}

fn walk(
    parent: &Directory,
    name: &str,
    logical: &str,
    visit: &mut impl FnMut(&str, &EntryInfo) -> Result<()>,
) -> Result<()> {
    if !valid_native_component(name) {
        return Err(unsafe_path(logical));
    }
    let Some(info) = parent.info(name).map_err(io)? else {
        return Ok(());
    };
    visit(logical, &info)?;
    if info.kind == Kind::Directory {
        let directory = parent.child(name).map_err(io)?;
        let mut children = directory.names().map_err(io)?;
        children.sort();
        for child in children {
            walk(&directory, &child, &format!("{logical}/{child}"), visit)?;
        }
    }
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
