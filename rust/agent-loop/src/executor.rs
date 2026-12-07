use std::path::Path;

use vesicle_harness::AssetStack;
use vesicle_permissions::ProcessExecutionPlan;
use vesicle_tools::{PreMutationHook, ToolExecutionResult};

use crate::provider::{ToolCall, ToolDefinition};

pub struct ToolExecutionContext<'a> {
    pub root: &'a Path,
    pub session_id: &'a str,
    pub engine: &'a str,
    pub shell_plan: Option<&'a ProcessExecutionPlan>,
    pub before_mutation: Option<&'a mut dyn PreMutationHook>,
}

pub trait ToolExecutor {
    fn execute(
        &mut self,
        call: &ToolCall,
        context: ToolExecutionContext<'_>,
    ) -> ToolExecutionResult;
}

/// Guarded filesystem tools always use the core path policy, including when
/// the host attaches additional executors.
pub struct GuardedFsToolExecutor<'a> {
    assets: &'a AssetStack<'a>,
    definitions: Vec<ToolDefinition>,
    extra: Option<&'a mut dyn ToolExecutor>,
}

impl<'a> GuardedFsToolExecutor<'a> {
    pub fn new(assets: &'a AssetStack<'a>, extra: Option<&'a mut dyn ToolExecutor>) -> Self {
        Self {
            assets,
            definitions: filesystem_tool_definitions(),
            extra,
        }
    }
}

impl ToolExecutor for GuardedFsToolExecutor<'_> {
    fn execute(
        &mut self,
        call: &ToolCall,
        context: ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        if self
            .definitions
            .iter()
            .any(|definition| definition.name() == call.name)
        {
            return vesicle_tools::execute(
                context.root,
                self.assets,
                &call.name,
                &call.arguments,
                context.before_mutation,
            );
        }
        if let Some(extra) = self.extra.as_mut() {
            return extra.execute(call, context);
        }
        ToolExecutionResult::failure(format!("No executor is available for {}.", call.name))
    }
}

pub fn filesystem_tool_definitions() -> Vec<ToolDefinition> {
    serde_json::from_str(vesicle_tools::schemas()).expect("bundled filesystem schemas")
}
