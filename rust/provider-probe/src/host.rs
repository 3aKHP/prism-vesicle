use crate::core::tools::checked_note;
use crate::{
    PROMPT,
    completion::ToolCall,
    journal::{Event, Journal},
    provider,
};
use serde_json::{Value, json};
use std::path::Path;

pub(super) async fn start(port: u16, root: &Path) -> Result<Value, &'static str> {
    let mut journal = Journal::open(root, true)?;
    journal.append(&Event::Start {
        prompt: PROMPT.into(),
    })?;
    let response = provider::first(port).await?;
    let [call]: [ToolCall; 1] = response
        .tool_calls
        .try_into()
        .map_err(|_| "host.expected_call")?;
    checked_note(&call)?;
    let pending = json!({"status":"pending", "call":call});
    journal.append(&Event::Proposal {
        content: response.content,
        call,
    })?;
    Ok(pending)
}

fn tool_result(allow: bool) -> String {
    if allow {
        json!({"ok":true,"result":"Wrote workspace/note.txt"}).to_string()
    } else {
        json!({"ok":false,"error":"Permission denied"}).to_string()
    }
}

pub(super) fn decide(root: &Path, id: &str, allow: bool) -> Result<Value, &'static str> {
    let mut journal = Journal::open(root, false)?;
    let events = journal.read()?;
    let [Event::Start { prompt }, Event::Proposal { call, .. }] = events.as_slice() else {
        return Err("host.no_pending_decision");
    };
    if prompt != PROMPT || call.id != id {
        return Err("host.decision_mismatch");
    }
    let note = checked_note(call)?;
    // Persist consumption before the first possible effect. An interrupted
    // decision is inspectable and never re-executed on a retry.
    journal.append(&Event::Decision {
        id: id.into(),
        allow,
    })?;
    if allow {
        note.write_new(root)?;
    }
    journal.append(&Event::ToolResult {
        id: id.into(),
        content: tool_result(allow),
    })?;
    Ok(json!({"status":"decided","id":id,"allowed":allow}))
}

pub(super) async fn resume(port: u16, root: &Path) -> Result<Value, &'static str> {
    let mut journal = Journal::open(root, false)?;
    let events = journal.read()?;
    let [
        Event::Start { prompt },
        Event::Proposal { content, call },
        Event::Decision { id, allow },
        Event::ToolResult {
            id: result_id,
            content: result,
        },
        tail @ ..,
    ] = events.as_slice()
    else {
        return Err("host.no_paired_result");
    };
    checked_note(call)?;
    if prompt != PROMPT || id != &call.id || result_id != id || result != &tool_result(*allow) {
        return Err("host.invalid_journal");
    }
    match tail {
        [Event::Continuing, Event::Reply { content }] if !content.is_empty() => {
            return Ok(json!({"status":"complete","reply":content}));
        }
        [Event::Continuing] => return Err("host.indeterminate_continuation"),
        [] => (),
        _ => return Err("host.invalid_journal"),
    }
    journal.append(&Event::Continuing)?;
    let final_response = provider::continue_after(port, prompt, content, call, result).await?;
    if !final_response.tool_calls.is_empty() {
        return Err("host.expected_final_text");
    }
    let output = json!({"status":"complete","reply":final_response.content});
    journal.append(&Event::Reply {
        content: final_response.content,
    })?;
    Ok(output)
}
