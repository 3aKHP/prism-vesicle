use std::collections::HashSet;

use vesicle_permissions::{
    PermissionClass, PermissionPolicyDecision, PermissionRuntimeOptions, ProcessExecutionPlan,
    ShellCommand, ShellPlanResolver, evaluate_permission_policy, permission_class_for_tool,
};

use crate::provider::{ToolCall, ToolDefinition};

pub struct PreparedCall {
    pub call: ToolCall,
    pub shell_plan: Option<ProcessExecutionPlan>,
}

pub enum HostCall {
    Execute(PreparedCall),
    Unavailable(ToolCall),
    InvalidShell { call: ToolCall, message: String },
}

#[derive(Default)]
pub struct ToolRoundPlan {
    pub host_calls: Vec<HostCall>,
    pub interactive_calls: Vec<ToolCall>,
    pub permission_required_calls: Vec<PreparedCall>,
}

pub fn plan_tool_round(
    calls: Vec<ToolCall>,
    tools: &[ToolDefinition],
    permission: &PermissionRuntimeOptions,
    shell: Option<&dyn ShellPlanResolver>,
) -> ToolRoundPlan {
    let names: HashSet<_> = tools.iter().map(ToolDefinition::name).collect();
    let mut plan = ToolRoundPlan::default();
    for call in calls {
        if !names.contains(call.name.as_str()) {
            plan.host_calls.push(HostCall::Unavailable(call));
            continue;
        }
        let class = permission_class_for_tool(&call.name);
        if class == PermissionClass::Interaction {
            plan.interactive_calls.push(call);
            continue;
        }
        let shell_plan = if class == PermissionClass::ArbitraryExec {
            match resolve_shell_plan(&call, permission, shell) {
                Ok(plan) => Some(plan),
                Err(message) => {
                    plan.host_calls
                        .push(HostCall::InvalidShell { call, message });
                    continue;
                }
            }
        } else {
            None
        };
        let prepared = PreparedCall { call, shell_plan };
        match evaluate_permission_policy(permission.mode, class) {
            PermissionPolicyDecision::Ask => plan.permission_required_calls.push(prepared),
            PermissionPolicyDecision::Allow => plan.host_calls.push(HostCall::Execute(prepared)),
        }
    }
    plan
}

pub(crate) fn resolve_shell_plan(
    call: &ToolCall,
    permission: &PermissionRuntimeOptions,
    resolver: Option<&dyn ShellPlanResolver>,
) -> Result<ProcessExecutionPlan, String> {
    resolver
        .ok_or("No shell plan resolver is available.")?
        .resolve(
            ShellCommand::parse(&call.arguments)?,
            &permission.shell_interpreter,
        )
}
