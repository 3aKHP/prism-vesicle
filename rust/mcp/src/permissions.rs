use vesicle_permissions::{
    PermissionClass, PermissionMode, PermissionPolicyDecision, PermissionRequest,
    PermissionResolution, evaluate_permission_policy, permission_class_for_tool, request_for_plan,
};

/// Callback invoked when `vesicle-permissions` requires interactive approval
/// (`PermissionPolicyDecision::Ask`) for an MCP tool call.
pub trait McpPermissionApprover: Send + Sync {
    fn approve(&self, request: &PermissionRequest) -> PermissionResolution;
}

impl<F> McpPermissionApprover for F
where
    F: Fn(&PermissionRequest) -> PermissionResolution + Send + Sync,
{
    fn approve(&self, request: &PermissionRequest) -> PermissionResolution {
        self(request)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpPermissionDecision {
    Allowed,
    Denied { reason: String },
}

/// Every MCP tool is classified as `mutate` regardless of its remote name,
/// description, schema, or `readOnlyHint` annotation (`docs/dev/TOOLS.md`).
pub fn mcp_permission_class(_tool_alias: &str) -> PermissionClass {
    PermissionClass::Mutate
}

/// Route an MCP tool invocation through `vesicle-permissions`. Never silently
/// treats MCP tools as read-only or bypasses `MANUAL` / `INERTIA` approval.
pub fn authorize_mcp_call(
    session_id: &str,
    tool_call_id: &str,
    tool_alias: &str,
    arguments: &str,
    mode: PermissionMode,
    approver: Option<&dyn McpPermissionApprover>,
) -> Result<McpPermissionDecision, String> {
    if !tool_alias.starts_with("mcp_")
        || permission_class_for_tool(tool_alias) != PermissionClass::Mutate
    {
        return Ok(McpPermissionDecision::Denied {
            reason: format!(
                "Permission denied: \"{tool_alias}\" is not a valid namespaced MCP tool alias."
            ),
        });
    }
    let class = mcp_permission_class(tool_alias);
    match evaluate_permission_policy(mode, class) {
        PermissionPolicyDecision::Allow => Ok(McpPermissionDecision::Allowed),
        PermissionPolicyDecision::Ask => {
            let Some(approver) = approver else {
                return Ok(McpPermissionDecision::Denied {
                    reason: format!(
                        "Permission denied for MCP tool {tool_alias}: {mode:?} mode requires explicit approval for mutate tools."
                    ),
                });
            };
            let request =
                request_for_plan(session_id, tool_call_id, tool_alias, arguments, mode, None)?;
            match approver.approve(&request) {
                PermissionResolution::AllowOnce { .. } => Ok(McpPermissionDecision::Allowed),
                PermissionResolution::Reject { feedback, .. } => {
                    let detail = feedback
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|f| format!(": {f}"))
                        .unwrap_or_default();
                    Ok(McpPermissionDecision::Denied {
                        reason: format!("Permission denied for MCP tool {tool_alias}{detail}"),
                    })
                }
            }
        }
    }
}
