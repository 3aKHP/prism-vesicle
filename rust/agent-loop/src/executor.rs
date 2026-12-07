use std::path::Path;

use vesicle_harness::AssetStack;
use vesicle_permissions::ProcessExecutionPlan;
use vesicle_process::{
    manager::ProcessManager,
    runtime::ProcessCancellation,
    tools::{ShellExecOptions, execute_shell_exec, execute_shell_output, execute_shell_stop},
};
use vesicle_tools::{PreMutationHook, ToolExecutionResult};

use crate::provider::{ToolCall, ToolDefinition};

pub struct ToolExecutionContext<'a> {
    pub root: &'a Path,
    pub session_id: &'a str,
    pub engine: &'a str,
    pub shell_interpreter: &'a str,
    pub shell_plan: Option<&'a ProcessExecutionPlan>,
    pub before_mutation: Option<&'a mut dyn PreMutationHook>,
}

pub trait ToolExecutor {
    fn process_manager(&self) -> Option<&ProcessManager> {
        None
    }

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
    pub(crate) fn assets(&self) -> &AssetStack<'_> {
        self.assets
    }

    pub fn new(assets: &'a AssetStack<'a>, extra: Option<&'a mut dyn ToolExecutor>) -> Self {
        Self {
            assets,
            definitions: filesystem_tool_definitions(),
            extra,
        }
    }
}

impl ToolExecutor for GuardedFsToolExecutor<'_> {
    fn process_manager(&self) -> Option<&ProcessManager> {
        self.extra
            .as_deref()
            .and_then(ToolExecutor::process_manager)
    }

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

/// Bridge the synchronous loop to a runtime that keeps background children
/// supervised while the provider or guarded filesystem executor is busy.
pub struct HostProcessToolExecutor {
    manager: ProcessManager,
    runtime: tokio::runtime::Runtime,
    cancellation: ProcessCancellation,
}

impl HostProcessToolExecutor {
    pub fn new(root: &Path, cancellation: ProcessCancellation) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            manager: ProcessManager::open(root)?,
            runtime,
            cancellation,
        })
    }

    pub fn shutdown(&self) -> Result<(), String> {
        self.runtime.block_on(self.manager.shutdown())
    }
}

impl ToolExecutor for HostProcessToolExecutor {
    fn process_manager(&self) -> Option<&ProcessManager> {
        Some(&self.manager)
    }

    fn execute(
        &mut self,
        call: &ToolCall,
        context: ToolExecutionContext<'_>,
    ) -> ToolExecutionResult {
        let session_id = Some(context.session_id);
        self.runtime.block_on(async {
            match call.name.as_str() {
                "shell_exec" if context.shell_plan.is_some() => {
                    execute_shell_exec(
                        context.root,
                        &call.id,
                        &call.arguments,
                        ShellExecOptions {
                            interpreter: context.shell_interpreter,
                            approved_plan: context.shell_plan,
                            manager: Some(&self.manager),
                            session_id,
                            cancellation: self.cancellation.clone(),
                        },
                    )
                    .await
                }
                "shell_exec" => {
                    ToolExecutionResult::failure("A host shell execution plan is required.")
                }
                "shell_output" => {
                    execute_shell_output(
                        &self.manager,
                        session_id,
                        &call.arguments,
                        &self.cancellation,
                    )
                    .await
                }
                "shell_stop" => {
                    execute_shell_stop(&self.manager, session_id, &call.arguments).await
                }
                _ => ToolExecutionResult::failure(format!(
                    "No executor is available for {}.",
                    call.name
                )),
            }
        })
    }
}
