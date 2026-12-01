use crate::completion::ToolCall;
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::Write,
    path::Path,
};

const NOTE_PATH: &str = "workspace/note.txt";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Note {
    path: String,
    content: String,
}

pub(crate) fn checked_note(call: &ToolCall) -> Result<Note, &'static str> {
    let note: Note = serde_json::from_str(&call.arguments).map_err(|_| "host.invalid_arguments")?;
    if call.name != "write_file" || !ToolCall::valid_id(&call.id) || note.path != NOTE_PATH {
        return Err("host.unsupported_call");
    }
    Ok(note)
}

impl Note {
    pub(crate) fn write_new(&self, root: &Path) -> Result<(), &'static str> {
        // Root belongs to this fixture. Reject all pre-existing workspaces,
        // including links and junctions. No model-supplied path reaches open.
        let workspace = root.join("workspace");
        fs::create_dir(&workspace).map_err(|_| "host.fresh_workspace_required")?;
        let staging = workspace.join(".pending-note");
        let mut file = File::create_new(&staging).map_err(|_| "host.write_failed")?;
        file.write_all(self.content.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| "host.write_failed")?;
        drop(file);
        // Publish all bytes at once without replacing an existing destination.
        fs::hard_link(&staging, root.join(NOTE_PATH)).map_err(|_| "host.publish_failed")?;
        fs::remove_file(staging).map_err(|_| "host.cleanup_failed")
    }
}
