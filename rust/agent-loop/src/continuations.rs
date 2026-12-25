use std::{collections::HashSet, fs::File};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use vesicle_permissions::{
    PermissionDecisionSource, PermissionRequest, PermissionResolution, execution_plan_hash,
    parse_permission_request, sha256_hex,
};
use vesicle_session::{SessionStore, SnapshotOptions, load_session_records, load_session_snapshot};

use crate::{
    interactions::{
        EngineSwitchRequest, GateDecision, GateRequest, GateResolution, QuestionOptionKind,
        UserQuestionAnswer, UserQuestionRequest, create_model_engine_transition, js_trim,
        render_engine_handoff_packet,
    },
    loop_runner::{Turn, active_user, error, lock_agent_loop, merge_metadata, omit_nulls, records},
    planner::{PreparedCall, resolve_shell_plan},
    provider::ToolCall,
    regenerate::Regeneration,
    types::{AgentLoop, LoopResult, ResolveEngineSwitchResult, RunPromptResult},
};

impl AgentLoop<'_> {
    pub fn resolve_permission(
        &mut self,
        session_id: &str,
        request_id: &str,
        plan_hash: Option<&str>,
        resolution: PermissionResolution,
    ) -> LoopResult<RunPromptResult> {
        let (_lock, mut turn, snapshot, regeneration) = self.resume(session_id)?;
        let all = load_session_records(self.options.root, session_id)?;
        let (request, remaining) =
            validate_durable_permission_request(session_id, &snapshot, &all, request_id)?;
        if request.quality_state.as_ref().is_some_and(Value::is_object) {
            return Err(error(
                "loop.permission_quality_unavailable",
                "Pending permission quality state requires its verified Harness and Rule Pack.",
            ));
        }
        let call = ToolCall {
            id: request.tool_call_id.clone(),
            name: request.tool_name.clone(),
            arguments: request.arguments.clone(),
        };
        let available = turn.tools.iter().any(|tool| tool.name() == call.name);
        let approval = matches!(resolution, PermissionResolution::AllowOnce { .. });
        let invalid_plan = |message| error("loop.permission_plan_changed", message);

        if approval && call.name == "shell_exec" {
            let supplied = plan_hash.ok_or_else(|| {
                error(
                    "loop.plan_hash_required",
                    "Approving shell_exec requires --plan-hash HASH.",
                )
            })?;
            if request.plan_hash.as_deref() != Some(supplied) {
                return Err(invalid_plan(
                    "The supplied approval hash does not match the pending shell execution plan.",
                ));
            }
        }
        // Hash the raw durable plan as well as the newly resolved plan. This
        // binds the approval to the original JSON shape and shell profile.
        let raw_plan = &snapshot["pendingPermission"]["executionPlan"];
        if !raw_plan.is_null()
            && request.plan_hash.as_deref() != Some(&sha256_hex(raw_plan.to_string()))
        {
            return Err(invalid_plan(
                "The stored shell execution plan does not match its approval hash; permission was not applied.",
            ));
        }
        let shell_plan = if approval && available && call.name == "shell_exec" {
            let current = resolve_shell_plan(&call, &turn.permission, self.shell_resolver)
                .map_err(|message| error("loop.permission_plan_changed", message))?;
            if request.plan_hash.as_deref() != Some(&execution_plan_hash(&current)) {
                return Err(invalid_plan(
                    "The approved shell execution plan changed before execution; permission was not applied.",
                ));
            }
            Some(current)
        } else {
            None
        };

        let mut metadata = json!({
            "kind": "permission-resolution", "requestId": request.id, "toolCallId": call.id,
            "toolName": call.name, "permissionMode": request.mode,
            "decisionSource": PermissionDecisionSource::User, "capabilityAvailable": available,
        });
        merge_metadata(&mut metadata, json!(resolution));
        let decision = if approval { "allow_once" } else { "reject" };
        let result = (|| {
            turn.append(
                "system",
                &format!("Permission {decision} for {}.", call.name),
                metadata,
            )?;
            let metadata = json!({
                "permissionRequestId": request.id, "permissionMode": request.mode, "decisionSource": PermissionDecisionSource::User,
            });
            match resolution {
                PermissionResolution::Reject { feedback, .. } => {
                    let message = feedback_text(
                        "Permission denied by the user.",
                        "Permission denied by the user. Feedback:",
                        feedback.as_deref(),
                    );
                    self.tool_failure(&mut turn, &call, &message, metadata)?;
                }
                PermissionResolution::AllowOnce { .. } if !available => {
                    self.tool_failure(&mut turn, &call,
                    &format!("Permission was not applied because {} is no longer in the current Engine's effective tool surface. The tool was not executed.", call.name), metadata)?;
                }
                PermissionResolution::AllowOnce { .. } => {
                    self.execute_prepared(&mut turn, PreparedCall { call, shell_plan }, metadata)?;
                }
            }
            let mut remaining = remaining.into_iter();
            while let Some(call) = remaining.next() {
                if !turn.tools.iter().any(|tool| tool.name() == call.name) {
                    self.execute_host_call(&mut turn, crate::planner::HostCall::Unavailable(call))?;
                    continue;
                }
                let shell_plan = if call.name == "shell_exec" {
                    match resolve_shell_plan(&call, &turn.permission, self.shell_resolver) {
                        Ok(plan) => Some(plan),
                        Err(message) => {
                            self.execute_host_call(
                                &mut turn,
                                crate::planner::HostCall::InvalidShell { call, message },
                            )?;
                            continue;
                        }
                    }
                } else {
                    None
                };
                return self.pause_permission(
                    &mut turn,
                    PreparedCall { call, shell_plan },
                    remaining.collect(),
                );
            }
            self.continue_turn(&mut turn)
        })();
        self.settle_prompt(&turn, regeneration.as_ref(), result)
    }

    pub fn resolve_gate(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        resolution: GateResolution,
    ) -> LoopResult<RunPromptResult> {
        let (_lock, mut turn, snapshot, regeneration) = self.resume(session_id)?;
        let (id, gate): (_, GateRequest) = pending(&snapshot, "pendingGate", "gate", tool_call_id)?;
        if !self.options.stop_gates.contains(&gate.gate) {
            return Err(error(
                "loop.undeclared_gate",
                format!(
                    "Gate {} is no longer declared by the active Engine.",
                    gate.gate
                ),
            ));
        }
        let feedback = resolution
            .feedback
            .as_deref()
            .filter(|text| !text.is_empty());
        let result = match resolution.decision {
            GateDecision::Confirm => feedback_text(
                "Confirmed. Proceed to the next phase.",
                "Confirmed. Note from user:",
                feedback,
            ),
            GateDecision::Reject => feedback_text(
                "User rejected proceeding for now without specific feedback. Ask what should change or discuss the blocked decision before retrying.",
                "User rejected proceeding for now. Discuss this or revise according to the user's note:",
                feedback,
            ),
        };
        let decision = resolution.decision.as_str();
        let follow_up = format!("[gate:{} resolved as {decision}]", gate.gate);
        let follow_up =
            feedback.map_or_else(|| follow_up.clone(), |text| format!("{follow_up} {text}"));
        let mut user = self.model_metadata();
        user["kind"] = json!("gate-resolution");
        let outcome = (|| {
            turn.append_batch(vec![
            turn.record("tool", &json!({"ok": true, "result": result}).to_string(), json!({
                "kind": "gate-resolution", "engine": self.options.engine, "name": "request_confirmation",
                "ok": true, "toolCallId": id, "gate": gate.gate, "decision": decision,
            })),
            turn.record("user", &follow_up, user),
        ])?;
            self.continue_turn(&mut turn)
        })();
        self.settle_prompt(&turn, regeneration.as_ref(), outcome)
    }

    pub fn resolve_user_question(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        answer: UserQuestionAnswer,
    ) -> LoopResult<RunPromptResult> {
        let (_lock, mut turn, snapshot, regeneration) = self.resume(session_id)?;
        let (id, question): (_, UserQuestionRequest) =
            pending(&snapshot, "pendingUserQuestion", "question", tool_call_id)?;
        if snapshot["pendingUserQuestion"]
            .get("delegationDecision")
            .is_some()
        {
            return Err(error(
                "loop.delegation_unavailable",
                "This question requires the Harness delegation runtime.",
            ));
        }
        let option = question.options.get(answer.selected_index).ok_or_else(|| {
            error(
                "loop.invalid_answer",
                "Selected question option is out of range.",
            )
        })?;
        if option.kind != QuestionOptionKind::Freeform && answer.freeform_text.is_some() {
            return Err(error(
                "loop.invalid_answer",
                "Freeform text requires the Answer freely option.",
            ));
        }
        let feedback = answer
            .freeform_text
            .as_deref()
            .filter(|text| !text.is_empty());
        let follow_up = match option.kind {
            QuestionOptionKind::Skip => format!(
                "[question:{} skipped] User skipped the question. Continue with best judgment.",
                question.header
            ),
            QuestionOptionKind::Freeform => format!(
                "[question:{} answered freely] {}",
                question.header,
                feedback
                    .map(js_trim)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("User selected Other but did not provide additional text.")
            ),
            QuestionOptionKind::Model => format!(
                "[question:{} answered] {} — {}",
                question.header, option.label, option.description
            ),
        };
        let mut payload = json!({
            "question": question.question, "selectedIndex": answer.selected_index,
            "label": option.label, "description": option.description, "kind": option.kind, "freeformText": feedback,
        });
        omit_nulls(&mut payload);
        let mut tool = json!({
            "engine": self.options.engine, "name": "ask_user_question", "ok": true, "toolCallId": id,
            "header": question.header, "question": question.question, "selectedIndex": answer.selected_index,
            "label": option.label, "kind": option.kind, "freeformText": feedback,
        });
        omit_nulls(&mut tool);
        let mut user = self.model_metadata();
        merge_metadata(
            &mut user,
            json!({
                "kind": "user-question-answer", "questionHeader": question.header, "selectedIndex": answer.selected_index,
                "label": option.label, "answerKind": option.kind,
            }),
        );
        let outcome = (|| {
            turn.append_batch(vec![
                turn.record(
                    "tool",
                    &json!({"ok": true, "answer": payload}).to_string(),
                    tool,
                ),
                turn.record("user", &follow_up, user),
            ])?;
            self.continue_turn(&mut turn)
        })();
        self.settle_prompt(&turn, regeneration.as_ref(), outcome)
    }

    pub fn resolve_engine_switch(
        &mut self,
        session_id: &str,
        tool_call_id: &str,
        resolution: GateResolution,
    ) -> LoopResult<ResolveEngineSwitchResult> {
        let (_lock, mut turn, snapshot, regeneration) = self.resume(session_id)?;
        let (id, request): (_, EngineSwitchRequest) =
            pending(&snapshot, "pendingEngineSwitch", "request", tool_call_id)?;
        let confirmed = resolution.decision == GateDecision::Confirm;
        let transition =
            create_model_engine_transition(self.options.engine, &request, resolution.decision);
        let result = if confirmed {
            let next = request
                .recommended_next_action
                .as_ref()
                .map_or_else(String::new, |next| {
                    format!(" Recommended next action: {next}")
                });
            format!(
                "Engine switch confirmed. Future turns will use \"{}\". Handoff summary: {}{next}",
                request.target_engine, request.handoff_summary
            )
        } else {
            feedback_text(
                "Engine switch rejected without specific feedback; stay in the current engine and ask what should change before retrying.",
                "Engine switch rejected; stay in the current engine. Discuss this or revise the handoff according to the user's note:",
                resolution.feedback.as_deref(),
            )
        };
        let mut metadata = json!({
            "engine": self.options.engine, "name": "request_engine_switch", "ok": true, "toolCallId": id,
            "confirmed": confirmed, "targetEngine": request.target_engine, "decision": resolution.decision,
            "feedback": resolution.feedback.filter(|feedback| !feedback.is_empty()), "transition": transition,
        });
        omit_nulls(&mut metadata);
        let mut records = vec![turn.record(
            "tool",
            &json!({"ok": true, "confirmed": confirmed, "result": result}).to_string(),
            metadata,
        )];
        if confirmed {
            let mut metadata = json!({
                "kind": "engine-switch", "engine": request.target_engine, "targetEngine": request.target_engine,
                "reason": request.reason, "handoffSummary": request.handoff_summary,
                "recommendedNextAction": request.recommended_next_action, "transition": transition,
            });
            omit_nulls(&mut metadata);
            records.extend([
                json!({"role": "system", "content": format!("Engine switched to {}.", request.target_engine), "metadata": metadata}),
                json!({"role": "user", "content": render_engine_handoff_packet(&transition),
                    "metadata": {"kind": "engine-handoff", "engine": request.target_engine, "transition": transition}}),
            ]);
        }
        let outcome = (|| {
            turn.append_batch(records)?;
            if confirmed {
                self.prompt_cache.0.remove(&turn.id);
                let mut context = self.turn_context(&turn);
                context.engine = request.target_engine;
                return Ok(ResolveEngineSwitchResult::EngineSwitched {
                    turn: context,
                    transition: Box::new(transition),
                });
            }
            Ok(ResolveEngineSwitchResult::Continued {
                result: Box::new(self.continue_turn(&mut turn)?),
            })
        })();
        self.settle_regeneration(
            &turn,
            regeneration.as_ref(),
            outcome,
            |result| match result {
                ResolveEngineSwitchResult::EngineSwitched { .. } => true,
                ResolveEngineSwitchResult::Continued { result } => {
                    matches!(result.as_ref(), RunPromptResult::Complete { .. })
                }
            },
        )
    }

    fn resume(
        &mut self,
        session_id: &str,
    ) -> LoopResult<(File, Turn, Value, Option<Regeneration>)> {
        let root = self.options.root;
        let store = SessionStore::open(root, session_id)?;
        let lock = lock_agent_loop(root)?;
        let snapshot = load_session_snapshot(root, session_id, SnapshotOptions::default())?;
        self.require_session_identity(&snapshot)?;
        let regeneration = Regeneration::recover(records(&snapshot))?;
        let mut turn = self.create_turn(store, session_id, &snapshot, true);
        if let Some(user) = active_user(records(&snapshot)) {
            turn.checkpoint = self.checkpoint(session_id, user)?;
            turn.checkpoint_message_id = turn.checkpoint.as_ref().map(|_| user.to_owned());
        }
        Ok((lock, turn, snapshot, regeneration))
    }

    fn continue_turn(&mut self, turn: &mut Turn) -> LoopResult<RunPromptResult> {
        turn.advance()?;
        self.run_loop(turn)
    }

    fn settle_prompt(
        &mut self,
        turn: &Turn,
        regeneration: Option<&Regeneration>,
        result: LoopResult<RunPromptResult>,
    ) -> LoopResult<RunPromptResult> {
        if result.is_err() {
            self.prompt_cache.0.remove(&turn.id);
        }
        self.settle_regeneration(turn, regeneration, result, |result| {
            matches!(result, RunPromptResult::Complete { .. })
        })
    }
}

/// Bind the caller's request to the active durable request and its still-open
/// assistant batch. Recover siblings from records so synthetic repair results
/// do not discard tool calls that were deliberately held behind approval.
pub fn validate_durable_permission_request(
    session_id: &str,
    snapshot: &Value,
    all_records: &[Value],
    request_id: &str,
) -> LoopResult<(PermissionRequest, Vec<ToolCall>)> {
    let invalid = |message| error("loop.invalid_permission_request", message);
    let request = parse_permission_request(&snapshot["pendingPermission"]).ok_or_else(|| {
        error(
            "loop.no_pending_permission",
            "No valid permission request is pending.",
        )
    })?;
    if request.id != request_id {
        return Err(invalid(
            "The request ID does not match the pending permission.",
        ));
    }
    if request.session_id != session_id || snapshot["sessionId"] != session_id {
        return Err(invalid(
            "Permission request session does not match the session being resumed.",
        ));
    }
    let already_resolved = all_records.iter().any(|record| {
        record["metadata"]["kind"] == "permission-resolution"
            && record["metadata"]["requestId"] == request.id
    });
    if already_resolved {
        return Err(invalid(
            "This permission request has already been resolved.",
        ));
    }
    let records = records(snapshot);
    let recorded = records.iter().rposition(|entry| {
        entry["metadata"]["kind"] == "permission-request"
            && parse_permission_request(&entry["metadata"]["request"]).as_ref() == Some(&request)
    });
    let assistant = records
        .iter()
        .rposition(|entry| entry["role"] == "assistant");
    let Some((assistant, _)) = assistant.zip(recorded).filter(|(a, r)| a < r) else {
        return Err(invalid(
            "Permission request does not match an unresolved tool call in this session.",
        ));
    };
    let answered: HashSet<_> = records[assistant + 1..]
        .iter()
        .filter_map(|entry| {
            let metadata = &entry["metadata"];
            (entry["role"] == "tool"
                || matches!(
                    metadata["kind"].as_str(),
                    Some("permission-resolution" | "process-started")
                ))
            .then(|| metadata["toolCallId"].as_str())
            .flatten()
        })
        .collect();
    let calls = snapshot["messages"]
        .as_array()
        .expect("projected messages")
        .iter()
        .find(|message| message["recordUuid"] == records[assistant]["uuid"])
        .and_then(|message| {
            serde_json::from_value::<Vec<ToolCall>>(message["toolCalls"].clone()).ok()
        })
        .unwrap_or_default();
    let matches_call = |id: &str, name: &str, arguments: &str| {
        id == request.tool_call_id && name == request.tool_name && arguments == request.arguments
    };
    let from_record = records[assistant]["metadata"]["toolCalls"]
        .as_array()
        .is_some_and(|calls| {
            calls.iter().any(|call| {
                call["id"] == request.tool_call_id
                    && call["name"] == request.tool_name
                    && call["arguments"] == request.arguments
            })
        });
    if answered.contains(request.tool_call_id.as_str())
        || !from_record
        || !calls
            .iter()
            .any(|call| matches_call(&call.id, &call.name, &call.arguments))
    {
        return Err(invalid(
            "Permission request does not match an unresolved tool call in this session.",
        ));
    }
    let remaining = calls
        .into_iter()
        .filter(|call| {
            call.id != request.tool_call_id
                && !answered.contains(call.id.as_str())
                && vesicle_permissions::permission_class_for_tool(&call.name)
                    != vesicle_permissions::PermissionClass::Interaction
        })
        .collect();
    Ok((request, remaining))
}

fn pending<T: DeserializeOwned>(
    snapshot: &Value,
    outer: &str,
    inner: &str,
    expected_call_id: &str,
) -> LoopResult<(String, T)> {
    if snapshot.get("pendingPermission").is_some() {
        return Err(error(
            "loop.pending_interaction",
            "Resolve tool permission before another interaction.",
        ));
    }
    let entry = &snapshot[outer];
    let id = entry["toolCallId"].as_str().ok_or_else(|| {
        error(
            "loop.no_pending_interaction",
            "No matching interaction is pending.",
        )
    })?;
    if id != expected_call_id {
        return Err(error(
            "loop.interaction_id_mismatch",
            "The tool call ID does not match the pending interaction.",
        ));
    }
    let request = serde_json::from_value(entry[inner].clone())
        .map_err(|err| error("loop.invalid_interaction", err.to_string()))?;
    Ok((id.into(), request))
}

fn feedback_text(default: &str, prefix: &str, feedback: Option<&str>) -> String {
    feedback
        .filter(|text| !text.is_empty())
        .map_or_else(|| default.into(), |text| format!("{prefix} {text}"))
}
