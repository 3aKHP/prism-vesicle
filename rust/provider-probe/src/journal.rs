use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Seek, Write},
    path::Path,
};

use crate::completion::ToolCall;

// Private fixture journal, deliberately distinguishable from a Vesicle session.
#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Event {
    Start {
        prompt: String,
    },
    StartWs {
        prompt: String,
    },
    StartEtl {
        prompt: String,
        harness: crate::harness::Identity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_fingerprint: Option<String>,
    },
    Proposal {
        content: String,
        call: ToolCall,
    },
    Decision {
        id: String,
        allow: bool,
    },
    ToolResult {
        id: String,
        content: String,
    },
    Continuing,
    Reply {
        content: String,
    },
}

const MAX_JOURNAL: u64 = 4 * 1024 * 1024;
pub(super) struct Journal {
    _lock: File,
    file: File,
}

fn plain_path(path: &Path, directory: bool) -> Result<(), &'static str> {
    let m = fs::symlink_metadata(path).map_err(|_| "host.invalid_project")?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err("host.invalid_project");
        }
    }
    if (directory && m.is_dir()) || (!directory && m.is_file()) {
        Ok(())
    } else {
        Err("host.invalid_project")
    }
}

#[cfg(unix)]
fn create_private_directory(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_directory(path: &Path) -> std::io::Result<()> {
    fs::create_dir(path)
}

impl Journal {
    pub fn open(root: &Path, fresh: bool) -> Result<Self, &'static str> {
        if fresh {
            create_private_directory(root).map_err(|_| "host.new_project_required")?;
        }
        plain_path(root, true)?;
        let lock_path = root.join("probe.lock");
        let journal_path = root.join("probe-session.jsonl");
        if !fresh {
            plain_path(&lock_path, false)?;
            plain_path(&journal_path, false)?;
        }
        let lock = File::options()
            .read(true)
            .write(true)
            .create_new(fresh)
            .open(lock_path)
            .map_err(|_| "host.lock_failed")?;
        lock.try_lock().map_err(|_| "host.busy")?;
        let file = File::options()
            .read(true)
            .append(true)
            .create_new(fresh)
            .open(journal_path)
            .map_err(|_| "host.journal_open_failed")?;
        Ok(Self { _lock: lock, file })
    }

    pub fn read(&mut self) -> Result<Vec<Event>, &'static str> {
        self.file.rewind().map_err(|_| "host.invalid_journal")?;
        let mut raw = String::new();
        (&mut self.file)
            .take(MAX_JOURNAL + 1)
            .read_to_string(&mut raw)
            .map_err(|_| "host.invalid_journal")?;
        if raw.len() as u64 > MAX_JOURNAL || !raw.ends_with('\n') {
            return Err("host.invalid_journal");
        }
        raw.lines()
            .map(|line| serde_json::from_str(line).map_err(|_| "host.invalid_journal"))
            .collect()
    }

    pub fn append(&mut self, event: &Event) -> Result<(), &'static str> {
        let mut line = serde_json::to_vec(event).map_err(|_| "host.invalid_event")?;
        line.push(b'\n');
        let len = self
            .file
            .metadata()
            .map_err(|_| "host.journal_write_failed")?
            .len();
        if len.saturating_add(line.len() as u64) > MAX_JOURNAL {
            return Err("host.journal_limit");
        }
        self.file
            .write_all(&line)
            .and_then(|_| self.file.sync_all())
            .map_err(|_| "host.journal_write_failed")
    }
}
