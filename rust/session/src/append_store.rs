use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

use crate::{
    SessionError,
    compact_checkpoint::{self, COMPACT_CHECKPOINT_KIND},
    identity, records, session_paths as paths,
    store::{self, MAX_SESSION_BYTES},
};

pub struct SessionStore {
    root: PathBuf,
    session_id: String,
}

impl SessionStore {
    /// Open an existing session. The head is always read from disk.
    pub fn open(root: &Path, session_id: &str) -> Result<Self, SessionError> {
        let store = Self::at(root, session_id)?;
        store::load_session_records(&store.root, session_id)?;
        Ok(store)
    }

    /// Prepare a session directory. The JSONL file is published by the first append.
    pub fn create(root: &Path, session_id: &str) -> Result<Self, SessionError> {
        let store = Self::at(root, session_id)?;
        let directory = paths::directory(&store.root, true)?;
        paths::check(&paths::file(&directory, session_id), false)?;
        Ok(store)
    }

    fn at(root: &Path, session_id: &str) -> Result<Self, SessionError> {
        paths::validate_id(session_id)?;
        Ok(Self {
            root: fs::canonicalize(root).map_err(SessionError::io)?,
            session_id: session_id.into(),
        })
    }

    pub fn head_uuid(&self) -> Result<Option<String>, SessionError> {
        match store::load_session_records(&self.root, &self.session_id) {
            Ok(records) => Ok(head(&records).map(str::to_owned)),
            Err(error) if error.code == "session.not_found" => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn append(&self, record: Value) -> Result<Value, SessionError> {
        self.append_one(Parent::Tail, record)
    }

    pub fn append_many(&self, records: Vec<Value>) -> Result<Vec<Value>, SessionError> {
        self.append_with(Parent::Tail, records)
    }

    pub fn append_at_parent(
        &self,
        parent: Option<&str>,
        record: Value,
    ) -> Result<Value, SessionError> {
        self.append_one(Parent::Explicit(parent), record)
    }

    pub fn append_if_head(
        &self,
        expected_head: Option<&str>,
        record: Value,
    ) -> Result<Value, SessionError> {
        self.append_one(Parent::Compare(expected_head), record)
    }

    fn append_one(&self, parent: Parent<'_>, record: Value) -> Result<Value, SessionError> {
        let mut appended = self.append_with(parent, vec![record])?;
        Ok(appended.pop().expect("one input record"))
    }

    fn append_with(
        &self,
        parent: Parent<'_>,
        inputs: Vec<Value>,
    ) -> Result<Vec<Value>, SessionError> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let directory = paths::directory(&self.root, false)?;
        let path = paths::file(&directory, &self.session_id);
        let lock_path = directory.join(format!("{}.jsonl.lock", self.session_id));
        let _lock = SessionLock::acquire(lock_path)?;
        let mut file = match paths::open_file(&path, OpenOptions::new().read(true).write(true)) {
            Ok(file) => Some(file),
            Err(error) if error.code == "session.not_found" => None,
            Err(error) => return Err(error),
        };
        let text = match file.as_mut() {
            Some(file) => store::read_session_text(file)?,
            None => String::new(),
        };
        let records = store::parse_session(&text, &self.session_id)?;
        let parent = parent.resolve(&records)?;
        let (appended, bytes) = prepare_append(&self.session_id, &records, parent, inputs, &text)?;
        #[cfg(unix)]
        let created = file.is_none();
        let mut file = match file {
            Some(file) => file,
            None => paths::open_file(&path, OpenOptions::new().write(true).create_new(true))?,
        };
        let original_len = file.seek(SeekFrom::End(0)).map_err(SessionError::io)?;
        if original_len + bytes.len() as u64 > MAX_SESSION_BYTES {
            return Err(SessionError::input_too_large());
        }
        if let Err(error) = file.write_all(&bytes) {
            let _ = file.set_len(original_len).and_then(|()| file.sync_data());
            return Err(SessionError::new("session.io_failed", error.to_string()));
        }
        file.sync_data().map_err(SessionError::commit_uncertain)?;
        #[cfg(unix)]
        if created {
            use std::os::unix::fs::OpenOptionsExt;
            File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(&directory)
                .and_then(|directory| directory.sync_all())
                .map_err(SessionError::commit_uncertain)?;
        }
        Ok(appended)
    }
}

fn head(records: &[Value]) -> Option<&str> {
    records.last().and_then(|record| record["uuid"].as_str())
}

enum Parent<'a> {
    Tail,
    Explicit(Option<&'a str>),
    Compare(Option<&'a str>),
}

impl<'a> Parent<'a> {
    fn resolve(self, records: &'a [Value]) -> Result<Option<&'a str>, SessionError> {
        let actual = head(records);
        match self {
            Self::Tail => Ok(actual),
            Self::Compare(expected) if actual == expected => Ok(actual),
            Self::Compare(expected) => Err(SessionError::new(
                "session.head_changed",
                format!(
                    "Session head changed while preparing the append (expected {}, found {}).",
                    expected.unwrap_or("empty"),
                    actual.unwrap_or("empty")
                ),
            )),
            Self::Explicit(parent) => {
                if parent.is_some_and(|id| !records.iter().any(|record| record["uuid"] == id)) {
                    return Err(SessionError::new(
                        "session.invalid_parent",
                        "The requested parent is absent from the session.",
                    ));
                }
                Ok(parent)
            }
        }
    }
}

fn prepare_append(
    session_id: &str,
    records: &[Value],
    parent: Option<&str>,
    inputs: Vec<Value>,
    existing_text: &str,
) -> Result<(Vec<Value>, Vec<u8>), SessionError> {
    let mut ids: HashSet<_> = records
        .iter()
        .filter_map(|record| record["uuid"].as_str().map(str::to_owned))
        .collect();
    let mut parent = json!(parent);
    let mut appended = Vec::with_capacity(inputs.len());
    let mut bytes = Vec::new();
    if !existing_text.is_empty() && !existing_text.ends_with('\n') {
        bytes.push(b'\n');
    }
    for mut record in inputs {
        validate_resume_payloads(&record)?;
        let fields = record.as_object_mut().ok_or_else(|| {
            SessionError::new(
                "session.invalid_record",
                "The appended record must be an object.",
            )
        })?;
        let uuid = loop {
            let next = new_uuid()?;
            if ids.insert(next.clone()) {
                break next;
            }
        };
        fields.insert("uuid".into(), json!(uuid));
        fields.insert("sessionId".into(), json!(session_id));
        fields.insert("parentUuid".into(), parent);
        let timestamp =
            DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true);
        fields.insert("ts".into(), json!(timestamp));
        let line = record.to_string();
        if (existing_text.len() + bytes.len() + line.len() + 1) as u64 > MAX_SESSION_BYTES {
            return Err(SessionError::input_too_large());
        }
        // Run the same structural parser used by the reader before making any change.
        records::normalize(
            crate::json::parse(&line, 0)?,
            records.len() + appended.len(),
            &Value::Null,
            &mut Some(session_id.into()),
            records::Scope::Full,
        )?;
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        parent = json!(uuid);
        appended.push(record);
    }
    Ok((appended, bytes))
}

fn validate_resume_payloads(record: &Value) -> Result<(), SessionError> {
    let metadata = &record["metadata"];
    validate_images(metadata)?;
    let checkpoint = &metadata["checkpoint"];
    if let Some(messages) = checkpoint["replacementMessages"].as_array() {
        for message in messages {
            validate_images(message)?;
        }
    }
    if record["role"] == "system" {
        if let Some(harness) = metadata.get("harness") {
            identity::validate(harness)?;
        }
        match metadata["kind"].as_str() {
            Some("session-migration") => {
                identity::validate_migration(&metadata["migration"])
                    .map_err(|message| SessionError::new("session.invalid_migration", message))?;
            }
            Some(COMPACT_CHECKPOINT_KIND) => {
                compact_checkpoint::parse_compact_checkpoint(checkpoint)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn validate_images(message: &Value) -> Result<(), SessionError> {
    if let Some(images) = message.get("images") {
        let images = images.as_array().ok_or_else(|| {
            SessionError::new(
                "attachment.invalid_reference",
                "Durable image references must be an array.",
            )
        })?;
        for image in images {
            vesicle_attachments::validate_reference(image).map_err(SessionError::attachment)?;
        }
    }
    Ok(())
}

// Use the same create-exclusive protocol as TypeScript so both runtimes
// serialize the head read and write on the same path.
struct SessionLock {
    path: PathBuf,
    #[cfg(unix)]
    handle: File,
    #[cfg(not(unix))]
    handle: Option<File>,
}

impl SessionLock {
    fn acquire(path: PathBuf) -> Result<Self, SessionError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            match paths::open_file(&path, &mut options) {
                Ok(handle) => {
                    return Ok(Self {
                        path,
                        #[cfg(unix)]
                        handle,
                        #[cfg(not(unix))]
                        handle: Some(handle),
                    });
                }
                Err(error) if error.code == "session.already_exists" => {
                    paths::check(&path, false)?;
                    if Instant::now() >= deadline {
                        return Err(SessionError::new(
                            "session.lock_timeout",
                            format!(
                                "Timed out waiting for {}. Verify that no writer is active before removing a stale lock.",
                                path.display()
                            ),
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let (Ok(held), Ok(current)) =
                (self.handle.metadata(), fs::symlink_metadata(&self.path))
                && (held.dev(), held.ino()) == (current.dev(), current.ino())
            {
                let _ = fs::remove_file(&self.path);
            }
        }
        #[cfg(not(unix))]
        {
            drop(self.handle.take());
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn new_uuid() -> Result<String, SessionError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|error| SessionError::new("session.random_failed", error.to_string()))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let value = u128::from_be_bytes(bytes);
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        value >> 96,
        (value >> 80) as u16,
        (value >> 64) as u16,
        (value >> 48) as u16,
        value & 0xffff_ffff_ffff
    ))
}
