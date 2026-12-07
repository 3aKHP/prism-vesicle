use std::{
    collections::HashSet,
    fs::{self, File},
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
    identity, provider_state, records,
    session_paths::{self as paths, Directory, FileAccess, StagedFile},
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
        let directory = Directory::open(&store.root, true)?;
        directory.check_file(&format!("{session_id}.jsonl"))?;
        Ok(store)
    }

    pub(crate) fn at(root: &Path, session_id: &str) -> Result<Self, SessionError> {
        paths::validate_id(session_id)?;
        Ok(Self {
            root: fs::canonicalize(root).map_err(SessionError::io)?,
            session_id: session_id.into(),
        })
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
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

    pub fn append_many_if_head(
        &self,
        expected_head: Option<&str>,
        records: Vec<Value>,
    ) -> Result<Vec<Value>, SessionError> {
        self.append_with(Parent::Compare(expected_head), records)
    }

    pub fn append_at_parent(
        &self,
        parent: Option<&str>,
        record: Value,
    ) -> Result<Value, SessionError> {
        self.append_one(Parent::Explicit(parent), record)
    }

    /// Publish a consecutive branch in one staged write, if the source head still owns the session.
    pub fn append_branch_if_head(
        &self,
        expected_head: &str,
        parent: Option<&str>,
        records: Vec<Value>,
    ) -> Result<Vec<Value>, SessionError> {
        self.append_with(
            Parent::Branch {
                expected_head,
                parent,
            },
            records,
        )
    }

    /// Compare the physical head and publish all explicit-parent records as
    /// one replacement under the append lock.
    pub fn append_at_parents_if_head(
        &self,
        expected_head: &str,
        records: Vec<(&str, Value)>,
    ) -> Result<Vec<Value>, SessionError> {
        let (parents, records): (Vec<_>, Vec<_>) = records.into_iter().unzip();
        self.append_with(
            Parent::ExplicitBatch {
                expected_head,
                parents: &parents,
            },
            records,
        )
    }

    /// Check the physical head while holding the append lock through one
    /// operation. The callback must not append to this session.
    pub fn with_expected_head<T>(
        &self,
        expected: &str,
        operation: impl FnOnce() -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        self.with_expected_head_writer(expected, |_| operation())
    }

    /// Keep the physical head pinned through an operation that may journal
    /// its own records, such as a guarded mutation with a checkpoint hook.
    pub fn with_expected_head_writer<T>(
        &self,
        expected: &str,
        operation: impl FnOnce(&mut HeadWriter<'_>) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let directory = Directory::open(&self.root, false)?;
        let _lock = SessionLock::acquire(&directory, format!("{}.jsonl.lock", self.session_id))?;
        let records = store::load_records(&directory, &self.session_id)?;
        require_head(Some(expected), head(&records))?;
        operation(&mut HeadWriter {
            store: self,
            directory: &directory,
            records,
        })
    }

    pub fn append_if_head(
        &self,
        expected_head: Option<&str>,
        record: Value,
    ) -> Result<Value, SessionError> {
        self.append_one(Parent::Compare(expected_head), record)
    }

    /// Run the guard under the append lock after checking the head and preparing the record.
    pub fn append_if_head_guarded(
        &self,
        expected_head: &str,
        record: Value,
        guard: impl FnOnce() -> Result<(), SessionError>,
    ) -> Result<Value, SessionError> {
        let directory = Directory::open(&self.root, false)?;
        let mut appended = self.append_locked(
            &directory,
            Parent::Compare(Some(expected_head)),
            vec![record],
            None,
            guard,
        )?;
        Ok(appended.pop().expect("one input record"))
    }

    /// Migration uses the same head comparison and record preparation as an ordinary
    /// CAS append, with an additional exact-source check and atomic publication.
    pub(crate) fn append_migration_if_head(
        &self,
        directory: &Directory,
        source: &str,
        expected_head: Option<&str>,
        input: Value,
    ) -> Result<Value, SessionError> {
        let mut appended = self.append_locked(
            directory,
            Parent::Compare(expected_head),
            vec![input],
            Some(source),
            || Ok(()),
        )?;
        Ok(appended.pop().expect("one input record"))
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
        let directory = Directory::open(&self.root, false)?;
        self.append_locked(&directory, parent, inputs, None, || Ok(()))
    }

    fn append_locked(
        &self,
        directory: &Directory,
        parent: Parent<'_>,
        inputs: Vec<Value>,
        archived_source: Option<&str>,
        guard: impl FnOnce() -> Result<(), SessionError>,
    ) -> Result<Vec<Value>, SessionError> {
        let _lock = SessionLock::acquire(directory, format!("{}.jsonl.lock", self.session_id))?;
        self.append_under_lock(directory, parent, inputs, archived_source, guard)
    }

    fn append_under_lock(
        &self,
        directory: &Directory,
        parent: Parent<'_>,
        inputs: Vec<Value>,
        archived_source: Option<&str>,
        guard: impl FnOnce() -> Result<(), SessionError>,
    ) -> Result<Vec<Value>, SessionError> {
        let name = format!("{}.jsonl", self.session_id);
        let mut file = match directory.open_file(&name, FileAccess::Update) {
            Ok(file) => Some(file),
            Err(error) if error.code == "session.not_found" => None,
            Err(error) => return Err(error),
        };
        let text = match file.as_mut() {
            Some(file) => store::read_session_text(file)?,
            None => String::new(),
        };
        let records = store::parse_session(&text, &self.session_id)?;
        let explicit_parents = match parent {
            Parent::ExplicitBatch { parents, .. } => Some(parents),
            _ => None,
        };
        let stage = archived_source.is_some()
            || matches!(parent, Parent::ExplicitBatch { .. } | Parent::Branch { .. });
        let parent = parent.resolve(&records)?;
        if archived_source.is_some_and(|source| source != text) {
            return Err(SessionError::new(
                "session.head_changed",
                "Session bytes changed while preparing the migration.",
            ));
        }
        let (appended, bytes) = prepare_append(
            &self.session_id,
            &records,
            parent,
            explicit_parents,
            inputs,
            &text,
        )?;
        if stage {
            drop(file);
            let staged = StagedFile::write(directory, &[text.as_bytes(), &bytes])?;
            guard()?;
            staged.replace(&name)?;
            return Ok(appended);
        }
        #[cfg(unix)]
        let created = file.is_none();
        let mut file = match file {
            Some(file) => file,
            None => directory.open_file(&name, FileAccess::Create)?,
        };
        let original_len = file.seek(SeekFrom::End(0)).map_err(SessionError::io)?;
        if original_len + bytes.len() as u64 > MAX_SESSION_BYTES {
            return Err(SessionError::input_too_large());
        }
        guard()?;
        if let Err(error) = file.write_all(&bytes) {
            file.set_len(original_len)
                .and_then(|()| file.sync_data())
                .map_err(SessionError::commit_uncertain)?;
            return Err(SessionError::new("session.io_failed", error.to_string()));
        }
        file.sync_data().map_err(SessionError::commit_uncertain)?;
        #[cfg(unix)]
        if created {
            directory.sync().map_err(SessionError::commit_uncertain)?;
        }
        Ok(appended)
    }
}

/// Scoped journal access owned by the session append lock.
pub struct HeadWriter<'a> {
    store: &'a SessionStore,
    directory: &'a Directory,
    records: Vec<Value>,
}

impl HeadWriter<'_> {
    pub fn records(&self) -> &[Value] {
        &self.records
    }

    pub fn head_uuid(&self) -> &str {
        head(&self.records).expect("locked existing head")
    }

    /// Publish a record by staged replacement while retaining head ownership.
    pub fn append_staged(&mut self, value: Value) -> Result<(), SessionError> {
        let head = self.head_uuid();
        let appended = self.store.append_under_lock(
            self.directory,
            Parent::ExplicitBatch {
                expected_head: head,
                parents: &[head],
            },
            vec![value],
            None,
            || Ok(()),
        )?;
        self.records.extend(appended);
        Ok(())
    }

    pub fn append(&mut self, value: Value) -> Result<(), SessionError> {
        let appended = self.store.append_under_lock(
            self.directory,
            Parent::Compare(Some(self.head_uuid())),
            vec![value],
            None,
            || Ok(()),
        )?;
        self.records.extend(appended);
        Ok(())
    }
}

pub(crate) fn head(records: &[Value]) -> Option<&str> {
    records.last().and_then(|record| record["uuid"].as_str())
}

pub(crate) enum Parent<'a> {
    Tail,
    Explicit(Option<&'a str>),
    ExplicitBatch {
        expected_head: &'a str,
        parents: &'a [&'a str],
    },
    Branch {
        expected_head: &'a str,
        parent: Option<&'a str>,
    },
    Compare(Option<&'a str>),
}

impl<'a> Parent<'a> {
    pub(crate) fn resolve(self, records: &'a [Value]) -> Result<Option<&'a str>, SessionError> {
        let actual = head(records);
        match self {
            Self::Tail => Ok(actual),
            Self::Branch {
                expected_head,
                parent,
            } => {
                require_head(Some(expected_head), actual)?;
                Self::Explicit(parent).resolve(records)
            }
            Self::Compare(expected) => {
                require_head(expected, actual)?;
                Ok(actual)
            }
            Self::Explicit(Some(parent)) => {
                records::validate_ancestry(records, Some(parent)).map_err(|error| {
                    if error.code == "session.head_not_found" {
                        SessionError::new(
                            "session.invalid_parent",
                            "The requested parent is absent from the session.",
                        )
                    } else {
                        error.into()
                    }
                })?;
                Ok(Some(parent))
            }
            Self::Explicit(None) => Ok(None),
            Self::ExplicitBatch {
                expected_head,
                parents,
            } => {
                require_head(Some(expected_head), actual)?;
                for parent in parents {
                    Self::Explicit(Some(parent)).resolve(records)?;
                }
                Ok(None)
            }
        }
    }
}

fn require_head(expected: Option<&str>, actual: Option<&str>) -> Result<(), SessionError> {
    if expected != actual {
        return Err(SessionError::new(
            "session.head_changed",
            format!(
                "Session head changed while preparing the append (expected {}, found {}).",
                expected.unwrap_or("empty"),
                actual.unwrap_or("empty"),
            ),
        ));
    }
    Ok(())
}

fn prepare_append(
    session_id: &str,
    records: &[Value],
    parent: Option<&str>,
    explicit_parents: Option<&[&str]>,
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
    for (index, mut record) in inputs.into_iter().enumerate() {
        if let Some(parents) = explicit_parents {
            parent = json!(parents[index]);
        }
        validate_resume_payloads(&record, parent.as_str(), head(records))?;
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

fn validate_resume_payloads(
    record: &Value,
    parent: Option<&str>,
    head: Option<&str>,
) -> Result<(), SessionError> {
    let metadata = &record["metadata"];
    validate_images(metadata)?;
    if record["role"] == "assistant"
        && let Some(state) = metadata.get("providerState")
    {
        provider_state::validate_for_projection(state, "Assistant provider state")?;
    }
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
                let checkpoint = compact_checkpoint::parse_compact_checkpoint(checkpoint)?;
                let source_head = checkpoint["sourceHeadUuid"].as_str();
                if source_head != parent || source_head != head {
                    return Err(SessionError::new(
                        "session.head_changed",
                        "The compact checkpoint source must match the current session head and append parent.",
                    ));
                }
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
pub(crate) struct SessionLock<'a> {
    directory: &'a Directory,
    name: String,
    handle: Option<File>,
}

impl<'a> SessionLock<'a> {
    pub(crate) fn acquire(directory: &'a Directory, name: String) -> Result<Self, SessionError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut contended = false;
        loop {
            match directory.open_file(&name, FileAccess::Lock) {
                Ok(handle) => {
                    return Ok(Self {
                        directory,
                        name,
                        handle: Some(handle),
                    });
                }
                Err(error)
                    if error.code == "session.already_exists"
                        || cfg!(windows) && error.code == "session.permission_denied" =>
                {
                    contended = contended
                        || error.code == "session.already_exists"
                        || matches!(directory.file_exists(&name), Ok(true));
                    if Instant::now() >= deadline {
                        if !contended {
                            return Err(error);
                        }
                        return Err(SessionError::new(
                            "session.lock_timeout",
                            format!(
                                "Timed out waiting for {name}. Verify that no writer is active before removing a stale lock.",
                            ),
                        ));
                    }
                    #[cfg(unix)]
                    directory.check_file(&name)?;
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl Drop for SessionLock<'_> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.directory.remove_lock(&self.name, handle);
        }
    }
}

pub(crate) fn new_uuid() -> Result<String, SessionError> {
    vesicle_permissions::new_uuid()
        .map_err(|error| SessionError::new("session.random_failed", error.to_string()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn locked_io_stays_in_the_opened_sessions_directory_after_rename() {
        let project = tempfile::tempdir().unwrap();
        let directory = Directory::open(project.path(), true).unwrap();
        let lock = SessionLock::acquire(&directory, "test.jsonl.lock".into()).unwrap();
        let sessions = project.path().join(".vesicle/sessions");
        let moved = sessions.with_file_name("moved");
        fs::rename(&sessions, &moved).unwrap();
        fs::create_dir(&sessions).unwrap();
        fs::write(sessions.join("test.jsonl.lock"), b"other writer").unwrap();
        fs::write(sessions.join("test.jsonl"), b"other transcript").unwrap();

        directory
            .open_file("test.jsonl", FileAccess::Create)
            .unwrap()
            .write_all(b"locked transcript")
            .unwrap();
        drop(lock);

        assert_eq!(
            fs::read(moved.join("test.jsonl")).unwrap(),
            b"locked transcript"
        );
        assert!(!moved.join("test.jsonl.lock").exists());
        assert_eq!(
            fs::read(sessions.join("test.jsonl")).unwrap(),
            b"other transcript"
        );
        assert_eq!(
            fs::read(sessions.join("test.jsonl.lock")).unwrap(),
            b"other writer"
        );
    }
}
