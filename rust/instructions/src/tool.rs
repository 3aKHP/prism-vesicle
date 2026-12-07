use serde::Serialize;
use serde_json::Value;

use crate::{
    ENGINES, InstructionEngine, InstructionOperation, InstructionRoots, InstructionScope,
    InstructionTarget, InstructionToolEvent, TargetLoadResult, load_instruction_target,
    resolve_effective_selection, store::valid_match, trim, update_instruction_target,
};

pub fn instruction_tool_definitions() -> &'static str {
    include_str!("schemas.json")
}

pub fn is_instruction_tool(name: &str) -> bool {
    matches!(name, "read_instructions" | "update_instructions")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstructionToolResult {
    pub ok: bool,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instruction_event: Option<InstructionToolEvent>,
}

pub fn execute_instruction_tool(
    name: &str,
    arguments: &str,
    roots: InstructionRoots<'_>,
    active: Option<InstructionEngine>,
) -> InstructionToolResult {
    let result = (|| {
        let args: Value =
            serde_json::from_str(arguments).map_err(|_| "Malformed JSON arguments.")?;
        let target = parse_target(&args)?;
        match name {
            "read_instructions" => read(roots, target, active),
            "update_instructions" => update(roots, target, active, &args),
            _ => Err("Unknown instruction tool.".into()),
        }
    })();
    match result {
        Ok((content, event)) => InstructionToolResult {
            ok: true,
            content,
            instruction_event: Some(event),
        },
        Err(content) => InstructionToolResult {
            ok: false,
            content,
            instruction_event: None,
        },
    }
}

fn parse_target(args: &Value) -> Result<InstructionTarget, String> {
    let scope = serde_json::from_value(args["scope"].clone())
        .map_err(|_| "scope must be 'user' or 'project'.")?;
    let engine = serde_json::from_value(args["engine"].clone()).map_err(|_| {
        let names = ENGINES.map(InstructionEngine::as_str).join(", ");
        format!("engine must be one of: all, {names}.")
    })?;
    Ok(InstructionTarget { scope, engine })
}

fn read(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
    active: Option<InstructionEngine>,
) -> Result<(String, InstructionToolEvent), String> {
    let mut event = InstructionToolEvent::new(target, InstructionOperation::Read);
    let name = &event.logical_name;
    let scope = target.scope;
    let selected = active.is_some_and(|engine| {
        resolve_effective_selection(roots, engine)
            .files()
            .any(|file| file.target == target)
    });
    let message = match load_instruction_target(roots, target) {
        TargetLoadResult::Absent => {
            format!("{name} [{scope}] does not exist (selectedForActiveEngine={selected}).")
        }
        TargetLoadResult::Invalid { diagnostic } => {
            return Err(format!(
                "{name} [{scope}] exists but is not a valid instruction file ({}); it cannot be read or updated until fixed.",
                diagnostic.kind
            ));
        }
        TargetLoadResult::File { file } => {
            let empty = if file.empty { " (empty override)" } else { "" };
            let message = format!(
                "Read {name} [{scope}] — {} bytes (sha256 {}), selectedForActiveEngine={selected}.{empty}\n\n{}",
                file.bytes,
                &file.sha256[..8],
                file.content
            );
            event.before_sha256 = Some(file.sha256.clone());
            event.after_sha256 = Some(file.sha256);
            event.bytes = file.bytes;
            message
        }
    };
    Ok((message, event))
}

fn update(
    roots: InstructionRoots<'_>,
    target: InstructionTarget,
    active: Option<InstructionEngine>,
    args: &Value,
) -> Result<(String, InstructionToolEvent), String> {
    let action = match args["action"].as_str() {
        Some("write") => InstructionOperation::Write,
        Some("delete") => InstructionOperation::Delete,
        _ => return Err("action must be 'write' or 'delete'.".into()),
    };
    if !args["summary"]
        .as_str()
        .is_some_and(|summary| !trim(summary).is_empty() && summary.encode_utf16().count() <= 160)
    {
        return Err("summary must be a 1–160 character string.".into());
    }
    let content = if action == InstructionOperation::Write {
        Some(
            args["content"]
                .as_str()
                .ok_or("content (string) is required for write.")?,
        )
    } else {
        if args.get("content").is_some() {
            return Err("content must be omitted for delete.".into());
        }
        None
    };
    let expected = args
        .get("ifMatchSha256")
        .map(|value| {
            value
                .as_str()
                .filter(|value| valid_match(value))
                .ok_or("ifMatchSha256 must be 'absent' or 64 lowercase hex characters.")
        })
        .transpose()?;
    let outcome = update_instruction_target(roots, target, action, content, expected)
        .map_err(|err| err.to_string())?;
    let event = outcome.event;
    let scope = target.scope;
    let name = &event.logical_name;
    let verb = if action == InstructionOperation::Write {
        "Wrote"
    } else {
        "Deleted"
    };
    let change = if outcome.changed {
        "applied"
    } else {
        "no change (already absent)"
    };
    let mut message = format!("{verb} {name} [{scope}] — {change}");
    if let Some(hash) = &event.after_sha256 {
        message.push_str(&format!(" (sha256 {}, {} bytes)", &hash[..8], event.bytes));
    }
    message.push('.');
    if !event.affected_engines.is_empty() {
        let engines = event
            .affected_engines
            .iter()
            .map(|engine| engine.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        message.push_str(&format!(" Affects: {engines}."));
    }
    if outcome.changed {
        message.push_str(
            if active.is_some_and(|engine| event.affected_engines.contains(&engine)) {
                " It takes effect on the next provider round."
            } else {
                " It applies when the affected engine next becomes active."
            },
        );
        let base = match scope {
            InstructionScope::Project => ".vesicle/instruction-backups",
            InstructionScope::User => "the user config directory's instruction-backups",
        };
        let backup = format!("{base}/{scope}-{name}.previous");
        let recovery = if event.before_sha256.is_some() {
            format!("copy {backup} back to {name}")
        } else {
            format!(
                "delete the newly created {name}; the prior absent state is recorded in {backup}.json"
            )
        };
        message.push_str(&format!(
            " /rewind does not restore Persistent Instructions; to recover manually, {recovery}."
        ));
    }
    Ok((message, event))
}
