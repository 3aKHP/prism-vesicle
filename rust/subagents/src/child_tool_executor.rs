use serde_json::{Map, Value, json};
use vesicle_agent_loop::provider::ToolCall;
use vesicle_checkpoints::file_history::FileCheckpointManager;
use vesicle_harness::AssetStack;
use vesicle_permissions::{
    PermissionAgent, PermissionDecisionSource, PermissionMode, PermissionPolicyDecision,
    PermissionResolution, create_permission_request, evaluate_permission_policy,
    permission_class_for_tool, timestamp,
};
use vesicle_session::SessionStore;
use vesicle_tools::{PreMutationHook, ToolExecutionResult};

use crate::types::{AgentCancellation, AgentInvocationContext, AgentSpec, MutationHookFn};

pub struct ChildToolExecution {
    pub result: ToolExecutionResult,
    pub permission_mode: PermissionMode,
    pub decision_source: PermissionDecisionSource,
}

pub struct ChildToolContext<'a> {
    pub call: &'a ToolCall,
    pub run_id: &'a str,
    pub handle: &'a str,
    pub spec: &'a AgentSpec,
    pub cancellation: &'a AgentCancellation,
    pub invocation: &'a AgentInvocationContext,
    pub assets: &'a AssetStack<'a>,
    pub session: &'a SessionStore,
    pub checkpoint_message_id: &'a str,
    pub claim_mutation: &'a MutationHookFn,
}

struct CombinedMutationHook<'a> {
    claim_mutation: &'a MutationHookFn,
    host_before_mutation: Option<&'a MutationHookFn>,
    checkpoint: FileCheckpointManager,
}

impl PreMutationHook for CombinedMutationHook<'_> {
    fn before_mutate(&mut self, paths: &[String]) -> Result<(), String> {
        (self.claim_mutation)(paths)?;
        if let Some(hook) = self.host_before_mutation {
            hook(paths)?;
        }
        self.checkpoint.before_mutate(paths)
    }
}

/// Execute one child tool call, relaying `Ask` decisions through the parent
/// `ToolPermissionBroker` before any mutation can occur.
pub async fn execute_child_tool(ctx: ChildToolContext<'_>) -> Result<ChildToolExecution, String> {
    let permission = &ctx.invocation.permission;
    let decision =
        evaluate_permission_policy(permission.mode, permission_class_for_tool(&ctx.call.name));
    if decision != PermissionPolicyDecision::Ask {
        let result = execute_approved_tool(&ctx)?;
        return Ok(ChildToolExecution {
            result,
            permission_mode: permission.mode,
            decision_source: PermissionDecisionSource::Policy,
        });
    }

    let mut request = create_permission_request(
        ctx.session.session_id(),
        &ctx.call.id,
        &ctx.call.name,
        &ctx.call.arguments,
        permission,
        None,
    )?;
    request.agent = Some(PermissionAgent {
        run_id: ctx.run_id.to_owned(),
        handle: ctx.handle.to_owned(),
        parent_session_id: ctx.spec.parent_session_id.clone(),
    });

    ctx.session
        .append(json!({
            "role": "system",
            "content": format!("Permission required for {}.", ctx.call.name),
            "metadata": {
                "kind": "permission-request",
                "request": request,
            },
        }))
        .map_err(|error| error.to_string())?;

    let resolution = if let Some(ref broker) = ctx.invocation.permission_broker {
        let request_id = request.id.clone();
        let receiver = broker.enqueue(request.clone());
        let (tx, rx) = tokio::sync::oneshot::channel();
        let waiter = tokio::task::spawn_blocking(move || {
            let _ = tx.send(receiver.recv());
        });
        tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => {
                broker.cancel(&request_id);
                let _ = waiter.await;
                PermissionResolution::Reject {
                    feedback: Some(
                        "The requesting SubAgent was cancelled before permission was resolved."
                            .into(),
                    ),
                    resolved_at: timestamp(),
                }
            }
            outcome = rx => match outcome {
                Ok(Ok(resolution)) => resolution,
                _ => PermissionResolution::Reject {
                    feedback: Some("Parent permission broker disconnected.".into()),
                    resolved_at: timestamp(),
                },
            }
        }
    } else {
        PermissionResolution::Reject {
            feedback: Some("No interactive parent permission broker is available.".into()),
            resolved_at: timestamp(),
        }
    };

    let (decision_label, resolved_at, feedback) = match &resolution {
        PermissionResolution::AllowOnce { resolved_at } => {
            ("allow_once", resolved_at.as_str(), None)
        }
        PermissionResolution::Reject {
            feedback,
            resolved_at,
        } => ("reject", resolved_at.as_str(), feedback.as_deref()),
    };

    let mut res_meta = Map::new();
    res_meta.insert("kind".into(), json!("permission-resolution"));
    res_meta.insert("requestId".into(), json!(request.id));
    res_meta.insert("toolCallId".into(), json!(ctx.call.id));
    res_meta.insert("decision".into(), json!(decision_label));
    res_meta.insert("resolvedAt".into(), json!(resolved_at));
    res_meta.insert("permissionMode".into(), json!(request.mode));
    res_meta.insert("decisionSource".into(), json!("user"));
    if let Some(fb) = feedback.filter(|s| !s.is_empty()) {
        res_meta.insert("feedback".into(), json!(fb));
    }

    ctx.session
        .append(json!({
            "role": "system",
            "content": format!("Permission {decision_label} for {}.", ctx.call.name),
            "metadata": Value::Object(res_meta),
        }))
        .map_err(|error| error.to_string())?;

    let result = match resolution {
        PermissionResolution::Reject { feedback, .. } => {
            let message = match feedback.filter(|s| !s.is_empty()) {
                Some(fb) => format!("Permission denied by the user. Feedback: {fb}"),
                None => "Permission denied by the user.".into(),
            };
            ToolExecutionResult::failure(message)
        }
        PermissionResolution::AllowOnce { .. } => execute_approved_tool(&ctx)?,
    };

    Ok(ChildToolExecution {
        result,
        permission_mode: permission.mode,
        decision_source: PermissionDecisionSource::User,
    })
}

fn execute_approved_tool(ctx: &ChildToolContext<'_>) -> Result<ToolExecutionResult, String> {
    if let Some(ref extra) = ctx.invocation.extra_tools
        && extra.has_tool(&ctx.call.name)
    {
        return Ok(extra.execute(
            ctx.call,
            &ctx.invocation.root_dir,
            ctx.invocation.vision_enabled,
            ctx.cancellation,
        ));
    }

    let checkpoint = FileCheckpointManager::open(
        &ctx.invocation.root_dir,
        ctx.session.session_id(),
        ctx.checkpoint_message_id,
    )
    .map_err(|error| error.to_string())?;
    let mut hook = CombinedMutationHook {
        claim_mutation: ctx.claim_mutation,
        host_before_mutation: ctx
            .invocation
            .before_mutation
            .as_deref()
            .map(|h| h as &MutationHookFn),
        checkpoint,
    };
    Ok(vesicle_tools::execute(
        &ctx.invocation.root_dir,
        ctx.assets,
        &ctx.call.name,
        &ctx.call.arguments,
        Some(&mut hook),
    ))
}

/// Format bounded user-visible progress from a child tool call's arguments.
pub fn agent_tool_progress(call: &ToolCall) -> String {
    let target = serde_json::from_str::<Value>(&call.arguments)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .and_then(|args| {
            ["path", "target", "source", "url", "query", "pattern"]
                .into_iter()
                .find_map(|key| {
                    args.get(key)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                })
        });
    match target {
        Some(raw) => {
            let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            let bounded: String = collapsed.chars().take(120).collect();
            format!("tool {} · {bounded}", call.name)
        }
        None => format!("tool {}", call.name),
    }
}
