use std::{ffi::OsStr, path::Path};

use vesicle_config::user_directory;
use vesicle_harness::{AssetStack, bundled_root, load_selection};
use vesicle_session::InspectError;
use vesicle_tools::ToolExecutionResult;

pub(super) fn exec(project: &OsStr, tool: &OsStr, args: &OsStr) -> Result<String, InspectError> {
    let output = match (tool.to_str(), args.to_str()) {
        (Some(tool), Some(args)) => {
            execute(Path::new(project), tool, args).unwrap_or_else(ToolExecutionResult::failure)
        }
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

fn execute(project: &Path, tool: &str, args: &str) -> Result<ToolExecutionResult, &'static str> {
    let project = project
        .canonicalize()
        .map_err(|_| "Project directory is unavailable.")?;
    if !project.is_dir() {
        return Err("Project path must be a directory.");
    }
    let configuration = user_directory()?;
    let configuration = Path::new(&configuration);
    let bundle = bundled_root()?;
    let selection = load_selection(&project, configuration, &bundle)?;
    let assets = AssetStack::new(&selection, &project, configuration, &bundle);
    Ok(vesicle_tools::execute(&project, &assets, tool, args, None))
}
