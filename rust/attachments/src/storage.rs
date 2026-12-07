use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    Error, MAX_FILE_BYTES, MAX_REFERENCES, MAX_TOTAL_BYTES, checked_path, open_attachment,
    redirected, reference,
};

#[derive(Debug)]
pub struct MaterializedImage {
    pub sha256: String,
    pub base64: String,
}

pub fn materialize_message_images(
    project_root: &Path,
    images: &[Value],
) -> Result<Vec<MaterializedImage>, Error> {
    if images.len() > MAX_REFERENCES {
        return Err(Error::new("attachment.reference_limit"));
    }
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let root = canonical_root(project_root)?;
    let mut total = 0;
    images
        .iter()
        .map(|image| {
            let attachment = reference::parse(image)?;
            total += attachment.bytes;
            if total > MAX_TOTAL_BYTES {
                return Err(Error::new("attachment.total_limit"));
            }
            let path = checked_path(&root, attachment.path)?;
            let bytes = read_bounded(&path, attachment.bytes)?;
            let hash = sha256(&bytes);
            if hash != attachment.hash {
                return Err(Error::new("attachment.hash_mismatch"));
            }
            if reference::media_type(&bytes) != Some(attachment.media_type) {
                return Err(Error::new("attachment.media_mismatch"));
            }
            Ok(MaterializedImage {
                sha256: hash,
                base64: STANDARD.encode(bytes),
            })
        })
        .collect()
}

pub fn store_attachment(
    project_root: &Path,
    bytes: &[u8],
    mime: &str,
    origin: &str,
    label: &str,
) -> Result<Value, Error> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Error::new("attachment.size_limit"));
    }
    if !["clipboard", "project", "mcp"].contains(&origin) {
        return Err(Error::new("attachment.invalid_reference"));
    }
    if reference::media_type(bytes) != Some(mime) {
        return Err(Error::new("attachment.media_mismatch"));
    }
    let extension = mime.strip_prefix("image/").expect("recognized media type");
    let extension = if extension == "jpeg" {
        "jpg"
    } else {
        extension
    };
    let hash = sha256(bytes);
    let root = canonical_root(project_root)?;
    let directory = create_store_directory(&root)?;
    let filename = format!("{hash}.{extension}");
    let relative = format!(".vesicle/attachments/{filename}");
    let destination = directory.join(filename);

    match fs::symlink_metadata(&destination) {
        Ok(_) => verify_existing(&root, &relative, bytes)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let write_error = || Error::new("attachment.write_failed");
            let mut temp =
                tempfile::NamedTempFile::new_in(&directory).map_err(|_| write_error())?;
            temp.write_all(bytes).map_err(|_| write_error())?;
            temp.as_file().sync_all().map_err(|_| write_error())?;
            // Publish without clobbering a concurrent writer or existing blob.
            match temp.persist_noclobber(&destination) {
                Ok(_) => {}
                Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                    verify_existing(&root, &relative, bytes)?;
                }
                Err(_) => return Err(write_error()),
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                fs::File::options()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                    .open(&directory)
                    .and_then(|dir| dir.sync_all())
                    .map_err(|_| write_error())?;
            }
        }
        Err(_) => return Err(Error::new("attachment.read_failed")),
    }
    let mut stored = json!({
        "id": format!("img_{}", &hash[..12]), "path": relative, "sha256": hash,
        "bytes": bytes.len(), "mediaType": mime, "source": origin
    });
    // Node basename uses the host's path separators and preserves dot names.
    let separators: &[_] = if cfg!(windows) { &['/', '\\'] } else { &['/'] };
    let label = if cfg!(windows)
        && label
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        && label.as_bytes().get(1) == Some(&b':')
    {
        &label[2..]
    } else {
        label
    };
    let filename = label
        .trim_end_matches(separators)
        .rsplit(separators)
        .next()
        .unwrap_or_default();
    if !filename.is_empty() {
        stored["filename"] = json!(filename);
    }
    Ok(stored)
}

fn canonical_root(project_root: &Path) -> Result<PathBuf, Error> {
    fs::canonicalize(project_root)
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| Error::new("attachment.invalid_project"))
}

fn create_store_directory(root: &Path) -> Result<PathBuf, Error> {
    let mut path = root.to_owned();
    for name in [".vesicle", "attachments"] {
        path.push(name);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return Err(Error::new("attachment.write_failed")),
        }
        let metadata =
            fs::symlink_metadata(&path).map_err(|_| Error::new("attachment.read_failed"))?;
        if redirected(&metadata)
            || !metadata.is_dir()
            || !fs::canonicalize(&path).is_ok_and(|resolved| resolved.starts_with(root))
        {
            return Err(Error::new("attachment.unsafe_path"));
        }
    }
    Ok(path)
}

fn verify_existing(root: &Path, relative: &str, bytes: &[u8]) -> Result<(), Error> {
    let path = checked_path(root, relative)?;
    if read_bounded(&path, bytes.len() as u64)? != bytes {
        return Err(Error::new("attachment.hash_mismatch"));
    }
    Ok(())
}

fn read_bounded(path: &Path, expected: u64) -> Result<Vec<u8>, Error> {
    let read_error = || Error::new("attachment.read_failed");
    let (file, metadata) = open_attachment(path)?;
    if metadata.len() != expected {
        return Err(Error::new("attachment.size_mismatch"));
    }
    let mut bytes = Vec::with_capacity(expected as usize);
    file.take(expected + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| read_error())?;
    if bytes.len() as u64 != expected {
        return Err(Error::new("attachment.size_mismatch"));
    }
    Ok(bytes)
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
