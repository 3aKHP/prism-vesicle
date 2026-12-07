use std::{ffi::OsStr, path::Path};

use vesicle_checkpoints::file_history::{
    FileCheckpointManager, file_checkpointing_enabled, lock_file_history,
};
use vesicle_config::user_directory;
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_session::InspectError;
use vesicle_tools::ToolExecutionResult;

pub(super) fn exec(
    project: &OsStr,
    tool: &OsStr,
    args: &OsStr,
    turn: Option<(&OsStr, &OsStr)>,
) -> Result<String, InspectError> {
    let output = match (tool.to_str(), args.to_str()) {
        (Some(tool), Some(args)) => execute(Path::new(project), tool, args, turn)
            .unwrap_or_else(ToolExecutionResult::failure),
        _ => ToolExecutionResult::failure("Tool name and JSON arguments must be UTF-8."),
    };
    serde_json::to_string(&output)
        .map(|mut json| {
            json.push('\n');
            json
        })
        .map_err(|_| InspectError {
            code: "tool.output_failed",
            line: None,
        })
}

fn execute(
    project: &Path,
    tool: &str,
    args: &str,
    turn: Option<(&OsStr, &OsStr)>,
) -> Result<ToolExecutionResult, String> {
    let project = project
        .canonicalize()
        .map_err(|_| "Project directory is unavailable.")?;
    if !project.is_dir() {
        return Err("Project path must be a directory.".into());
    }
    let configuration = user_directory()?;
    let configuration = Path::new(&configuration);
    let bundle = bundled_root()?;
    let selection = load_selection(&project, configuration, &bundle)?;
    let assets = AssetStack::new(&selection, &project, configuration, &bundle);
    if let Some((session, message)) = turn {
        let session = session
            .to_str()
            .filter(|value| !value.is_empty())
            .ok_or("Invalid checkpoint session ID.")?;
        let message = message
            .to_str()
            .filter(|value| !value.is_empty())
            .ok_or("Invalid checkpoint message ID.")?;
        if file_checkpointing_enabled() {
            let _lock = lock_file_history(&project).map_err(|error| error.to_string())?;
            let mut manager = FileCheckpointManager::open(&project, session, message)
                .map_err(|error| error.to_string())?;
            return Ok(vesicle_tools::execute(
                &project,
                &assets,
                tool,
                args,
                Some(&mut manager),
            ));
        }
    }
    Ok(vesicle_tools::execute(&project, &assets, tool, args, None))
}
