//! Guarded, provider-independent filesystem tools.

mod definitions;
mod listing;
mod mutate;
mod path_policy;
mod query;
mod read;
pub mod roots;
pub mod skill_mount;

pub use definitions::schemas;
pub use listing::observe_project_state_root;
pub use mutate::PreMutationHook;
pub use skill_mount::SkillMount;

/// Filesystem primitives shared with host checkpoint operations. Names passed
/// to a directory handle must be validated single path components.
pub mod guarded_fs {
    pub use crate::mutate::Stage as StagedRegular;
    pub use crate::path_policy::directory::{Directory, EntryInfo, Kind};
    pub use crate::path_policy::valid_native_component;
}

use std::path::Path;

use definitions::Tool;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use vesicle_harness::AssetStack;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecutionResult {
    pub ok: bool,
    pub result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_event: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_event: Option<Value>,
    #[serde(default, rename = "webEvent", skip_serializing_if = "Option::is_none")]
    pub web_event: Option<Value>,
    #[serde(default, rename = "mcpEvent", skip_serializing_if = "Option::is_none")]
    pub mcp_event: Option<Value>,
    #[serde(
        default,
        rename = "skillEvent",
        skip_serializing_if = "Option::is_none"
    )]
    pub skill_event: Option<Value>,
    #[serde(
        default,
        rename = "agentEvent",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_event: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<Value>>,
}

impl ToolExecutionResult {
    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            result: message.into(),
            file_event: None,
            process_event: None,
            web_event: None,
            mcp_event: None,
            skill_event: None,
            agent_event: None,
            images: None,
        }
    }

    fn success(result: String, operation: &str, changed: bool, mut fields: Value) -> Self {
        fields["kind"] = json!("file_operation");
        fields["operation"] = json!(operation);
        fields["changed"] = json!(changed);
        Self {
            ok: true,
            result,
            file_event: Some(fields),
            process_event: None,
            web_event: None,
            mcp_event: None,
            skill_event: None,
            agent_event: None,
            images: None,
        }
    }
}

/// Execute one tool against an existing project and its active asset stack.
pub fn execute(
    project: &Path,
    assets: &AssetStack<'_>,
    tool: &str,
    args: &str,
    hook: Option<&mut dyn PreMutationHook>,
) -> ToolExecutionResult {
    execute_with_skills(project, assets, None, tool, args, hook)
}

/// Execute one tool with an optional read-only `skills/` mount for activated Skills.
pub fn execute_with_skills(
    project: &Path,
    assets: &AssetStack<'_>,
    skill_mount: Option<&dyn SkillMount>,
    tool: &str,
    args: &str,
    hook: Option<&mut dyn PreMutationHook>,
) -> ToolExecutionResult {
    execute_checked(project, assets, skill_mount, tool, args, hook)
        .unwrap_or_else(|error| ToolExecutionResult::failure(error.0))
}

struct Error(String);

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self(message.into())
    }
}

impl From<String> for Error {
    fn from(message: String) -> Self {
        Self(message)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        use std::io::ErrorKind;
        let code = match error.kind() {
            ErrorKind::NotFound => "ENOENT",
            ErrorKind::AlreadyExists => "EEXIST",
            ErrorKind::NotADirectory => "ENOTDIR",
            ErrorKind::IsADirectory => "EISDIR",
            ErrorKind::PermissionDenied => "EACCES",
            ErrorKind::DirectoryNotEmpty => "ENOTEMPTY",
            ErrorKind::CrossesDevices => "EXDEV",
            _ => return Self(format!("Filesystem operation failed: {error}")),
        };
        Self(format!("{code}: {error}"))
    }
}

type Result<T> = std::result::Result<T, Error>;

fn execute_checked(
    project: &Path,
    assets: &AssetStack<'_>,
    skill_mount: Option<&dyn SkillMount>,
    tool: &str,
    args: &str,
    hook: Option<&mut dyn PreMutationHook>,
) -> Result<ToolExecutionResult> {
    let tool =
        Tool::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(tool))
            .map_err(|_| format!("Unknown tool: {tool}"))?;
    let project = project
        .canonicalize()
        .map_err(|_| "Project directory is unavailable.")?;
    if !project.is_dir() {
        return Err("Project path must be a directory.".into());
    }
    let root = path_policy::Directory::open(&project)?;
    let args = if args.is_empty() { "{}" } else { args };
    match tool {
        Tool::StatPath => read::stat(&root, assets, skill_mount, parse(args)?),
        Tool::ListDirectory => listing::list(&root, assets, skill_mount, parse(args)?),
        Tool::GrepFiles => query::grep(&root, assets, skill_mount, parse(args)?),
        Tool::ReadFile => read::text(&root, assets, skill_mount, parse(args)?),
        Tool::ViewImage => read::image(&project, &root, assets, skill_mount, parse(args)?),
        _ => mutate::execute(&root, assets, tool, args, hook),
    }
}

fn parse<T: DeserializeOwned>(args: &str) -> Result<T> {
    serde_json::from_str(args).map_err(|error| format!("Invalid tool arguments: {error}").into())
}

#[derive(serde::Deserialize)]
struct PathArgs {
    path: String,
}
