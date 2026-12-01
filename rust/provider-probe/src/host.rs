use crate::core::tools::{Note, checked_note};
use crate::{
    PROMPT,
    completion::ToolCall,
    harness::{self, Harness, Identity},
    journal::{Event, Journal},
    provider,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Gate {
    gate: String,
    summary: String,
}

enum Action {
    Write(Note),
    Confirm(Gate),
}

impl Action {
    fn checked(call: &ToolCall, engine: Option<&Harness>) -> Result<Self, &'static str> {
        if !ToolCall::valid_id(&call.id) {
            return Err("host.unsupported_call");
        }
        match call.name.as_str() {
            "write_file" if engine.is_none_or(|value| value.write_file) => {
                Ok(Self::Write(checked_note(call)?))
            }
            "request_confirmation" => {
                let gate: Gate =
                    serde_json::from_str(&call.arguments).map_err(|_| "host.invalid_gate")?;
                if gate.summary.trim().is_empty()
                    || !engine.is_some_and(|value| value.stop_gates.contains(&gate.gate))
                {
                    return Err("host.undeclared_gate");
                }
                Ok(Self::Confirm(gate))
            }
            _ => Err("host.unsupported_call"),
        }
    }

    fn result(&self, approved: bool) -> String {
        match (self, approved) {
            (Self::Write(_), true) => json!({"ok":true,"result":"Wrote workspace/note.txt"}),
            (Self::Write(_), false) => json!({"ok":false,"error":"Permission denied"}),
            (Self::Confirm(_), true) => json!({"ok":true,"result":"Confirmed. Proceed to the next phase."}),
            (Self::Confirm(_), false) => json!({"ok":true,"result":"User rejected proceeding for now without specific feedback. Ask what should change or discuss the blocked decision before retrying."}),
        }
        .to_string()
    }
}

pub(super) enum Vote {
    Permission(bool),
    Workflow(bool),
}

impl Vote {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "allow" => Some(Self::Permission(true)),
            "deny" => Some(Self::Permission(false)),
            "confirm" => Some(Self::Workflow(true)),
            "reject" => Some(Self::Workflow(false)),
            _ => None,
        }
    }
}

fn reload(identity: Option<&Identity>, prompt: &str) -> Result<Option<Harness>, &'static str> {
    if !valid_prompt(prompt) {
        return Err("host.invalid_prompt");
    }
    if let Some(identity) = identity {
        let engine = harness::bundled()?;
        if &engine.identity != identity {
            return Err("host.harness_changed");
        }
        Ok(Some(engine))
    } else if prompt == PROMPT {
        Ok(None)
    } else {
        Err("host.invalid_journal")
    }
}

fn valid_prompt(prompt: &str) -> bool {
    !prompt.trim().is_empty() && prompt.len() <= 8192
}

pub(super) async fn start(
    port: u16,
    root: &Path,
    prompt: &str,
    engine: Option<Harness>,
) -> Result<Value, &'static str> {
    if !valid_prompt(prompt) {
        return Err("host.invalid_prompt");
    }
    let mut journal = Journal::open(root, true)?;
    let response = {
        // The journal records the same identity used to construct this request.
        let event = match engine.as_ref() {
            Some(value) => Event::StartEtl {
                prompt: prompt.into(),
                harness: value.identity.clone(),
            },
            None => Event::Start {
                prompt: prompt.into(),
            },
        };
        journal.append(&event)?;
        provider::start(port, prompt, engine.as_ref()).await?
    };
    let [call]: [ToolCall; 1] = response
        .tool_calls
        .try_into()
        .map_err(|_| "host.expected_call")?;
    Action::checked(&call, engine.as_ref())?;
    let pending = json!({"status":"pending","call":call});
    journal.append(&Event::Proposal {
        content: response.content,
        call,
    })?;
    Ok(pending)
}

fn start_context(event: &Event) -> Result<(&str, Option<Harness>), &'static str> {
    match event {
        Event::Start { prompt } => Ok((prompt, reload(None, prompt)?)),
        Event::StartEtl { prompt, harness } => Ok((prompt, reload(Some(harness), prompt)?)),
        _ => Err("host.invalid_journal"),
    }
}

pub(super) fn decide(root: &Path, id: &str, vote: Vote) -> Result<Value, &'static str> {
    let mut journal = Journal::open(root, false)?;
    let events = journal.read()?;
    let [start, Event::Proposal { call, .. }] = events.as_slice() else {
        return Err("host.no_pending_decision");
    };
    if call.id != id {
        return Err("host.decision_mismatch");
    }
    let (_, engine) = start_context(start)?;
    let action = Action::checked(call, engine.as_ref())?;
    let allowed = match (&action, vote) {
        (Action::Write(_), Vote::Permission(value))
        | (Action::Confirm(_), Vote::Workflow(value)) => value,
        _ => return Err("host.decision_kind_mismatch"),
    };
    // Persist consumption before the first possible effect.
    journal.append(&Event::Decision {
        id: id.into(),
        allow: allowed,
    })?;
    if let (Action::Write(note), true) = (&action, allowed) {
        note.write_new(root)?;
    }
    journal.append(&Event::ToolResult {
        id: id.into(),
        content: action.result(allowed),
    })?;
    Ok(json!({"status":"decided","id":id,"allowed":allowed}))
}

pub(super) async fn resume(port: u16, root: &Path) -> Result<Value, &'static str> {
    let mut journal = Journal::open(root, false)?;
    let events = journal.read()?;
    let [
        start,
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
    let (prompt, engine) = start_context(start)?;
    let action = Action::checked(call, engine.as_ref())?;
    if id != &call.id || result_id != id || result != &action.result(*allow) {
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
    let follow_up = match &action {
        Action::Confirm(gate) => {
            let decision = if *allow { "confirm" } else { "reject" };
            Some(format!("[gate:{} resolved as {decision}]", gate.gate))
        }
        Action::Write(_) => None,
    };
    let final_response = provider::continue_after(
        port,
        prompt,
        content,
        call,
        result,
        engine.as_ref(),
        follow_up.as_deref(),
    )
    .await?;
    if !final_response.tool_calls.is_empty() {
        return Err("host.expected_final_text");
    }
    let output = json!({"status":"complete","reply":final_response.content});
    journal.append(&Event::Reply {
        content: final_response.content,
    })?;
    Ok(output)
}
