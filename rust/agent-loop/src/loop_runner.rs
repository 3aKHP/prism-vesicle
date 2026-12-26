use std::{collections::HashMap, fs::File, path::Path};

use serde_json::{Value, json};
use vesicle_checkpoints::{
    file_history::{FileCheckpointManager, file_checkpointing_enabled, lock_file_history},
    rewind::is_selectable_user_record,
};
use vesicle_compact::{CompactionObservation, estimate_request_tokens, has_pending_interaction};
use vesicle_instructions::{
    InstructionEngine, InstructionOperation, InstructionToolEvent, execute_instruction_tool,
    instruction_tool_definitions, is_instruction_tool,
};
use vesicle_permissions::{
    PermissionDecisionSource, PermissionMode, PermissionRuntimeOptions, execution_plan_hash,
    request_for_plan, restore_permission_mode,
};
use vesicle_process::delivery::{
    BackgroundMaterialization, materialize_background_process_notifications,
    track_background_process_completion,
};
use vesicle_session::{
    HeadWriter, SessionError, SessionStore, SnapshotHead, SnapshotOptions, load_session_records,
    load_session_snapshot,
};
use vesicle_tools::{
    PreMutationHook, ToolExecutionResult, guarded_fs::Directory, roots::ensure_writable_roots,
};

use crate::{
    arguments::validate_tool_call_arguments,
    events::AgentLoopEvent,
    executor::{ToolExecutionContext, ToolExecutor},
    interactions::{
        js_trim, parse_engine_switch_request, parse_gate_request, parse_user_question_request,
    },
    planner::{HostCall, PreparedCall, plan_tool_round},
    provider::{
        ProviderAttemptCommitBarrier, ProviderStreamEvent, ToolCall, ToolDefinition,
        VesicleRequest, VesicleResponse,
    },
    types::{AgentLoop, ExecutionRound, LoopResult, RunPromptResult, TurnContext, new_identity},
};

pub const MAX_TOOL_ITERATIONS: usize = 40;
pub const MAX_CONSECUTIVE_FAILED_TOOLS: usize = 4;

pub(crate) struct Turn {
    pub store: SessionStore,
    pub id: String,
    pub head: Option<String>,
    pub round: Option<ExecutionRound>,
    pub checkpoint: Option<FileCheckpointManager>,
    pub checkpoint_message_id: Option<String>,
    pub permission: PermissionRuntimeOptions,
    pub tools: Vec<ToolDefinition>,
    pub system: crate::turn_prompt::TurnSystem,
    pub(crate) wire_notifications: Vec<(usize, String)>,
    pub(crate) compaction_observation: CompactionObservation,
    last_request_estimate: Option<usize>,
}

impl Turn {
    pub(crate) fn append(
        &mut self,
        role: &str,
        content: &str,
        metadata: Value,
    ) -> LoopResult<Value> {
        self.append_record(self.record(role, content, metadata))
    }

    pub(crate) fn append_record(&mut self, record: Value) -> LoopResult<Value> {
        let record = self.store.append_if_head(self.head.as_deref(), record)?;
        self.head = Some(uuid(&record).into());
        Ok(record)
    }

    pub(crate) fn append_batch(&mut self, records: Vec<Value>) -> LoopResult<()> {
        let appended = self
            .store
            .append_many_if_head(self.head.as_deref(), records)?;
        self.head = appended.last().map(|record| uuid(record).into());
        Ok(())
    }

    pub(crate) fn expected_head(&self) -> &str {
        self.head.as_deref().expect("existing turn head")
    }

    fn with_locked_head<T>(
        &mut self,
        operation: impl FnOnce(&Self, &mut HeadWriter<'_>) -> LoopResult<T>,
    ) -> LoopResult<T> {
        let mut next = None;
        let result = self
            .store
            .with_expected_head_writer(self.expected_head(), |writer| {
                let result = operation(self, writer);
                next = Some(writer.head_uuid().to_owned());
                result
            });
        if let Some(head) = next {
            self.head = Some(head);
        }
        result
    }

    pub(crate) fn initialize_checkpoint(&mut self, root: &Path) -> LoopResult<()> {
        if self.checkpoint.is_some() {
            let _lock = lock_file_history(root)?;
            self.with_locked_head(|turn, writer| {
                turn.checkpoint
                    .as_ref()
                    .expect("active checkpoint")
                    .initialize_locked(writer)
            })?;
        }
        Ok(())
    }

    pub(crate) fn record(&self, role: &str, content: &str, mut metadata: Value) -> Value {
        if let Some(round) = &self.round {
            metadata["logicalTurnId"] = json!(round.logical_turn_id);
            metadata["providerRoundId"] = json!(round.provider_round_id);
        }
        json!({"role": role, "content": content, "metadata": metadata})
    }

    pub(crate) fn insert_wire_notifications(&self, messages: &mut Vec<Value>) {
        for (index, packet) in &self.wire_notifications {
            messages.insert(
                (*index).min(messages.len()),
                json!({"role": "user", "content": packet}),
            );
        }
    }

    pub(crate) fn advance(&mut self) -> LoopResult<()> {
        if let Some(round) = &mut self.round {
            round.advance()?;
        }
        Ok(())
    }
}

impl AgentLoop<'_> {
    pub fn run_prompt(
        &mut self,
        session_id: Option<&str>,
        input: &str,
    ) -> LoopResult<RunPromptResult> {
        self.run_prompt_with_options(session_id, input, None, None)
    }

    /// Execute a prompt turn with optional explicit `parent_uuid` branching
    /// (after `/rewind`) and optional validated image attachment metadata.
    pub fn run_prompt_with_options(
        &mut self,
        session_id: Option<&str>,
        input: &str,
        parent_uuid: Option<Option<&str>>,
        images: Option<Vec<Value>>,
    ) -> LoopResult<RunPromptResult> {
        let has_images = images.as_ref().is_some_and(|imgs| !imgs.is_empty());
        if js_trim(input).is_empty() && !has_images {
            return Err(error("loop.empty_prompt", "A user prompt is required."));
        }
        let id = session_id
            .map(str::to_owned)
            .map_or_else(|| new_identity("session"), Ok)?;
        let root = self.options.root;
        let store = SessionStore::create(root, &id)?;
        let _lock = lock_agent_loop(root)?;
        let head = store.head_uuid()?;
        let snapshot = if let Some(explicit_parent) = parent_uuid {
            match explicit_parent {
                Some(parent) => load_session_snapshot(
                    root,
                    &id,
                    SnapshotOptions {
                        head: SnapshotHead::At(parent),
                        ..SnapshotOptions::default()
                    },
                )?,
                None => Value::Null,
            }
        } else if head.is_some() {
            load_session_snapshot(root, &id, SnapshotOptions::default())?
        } else {
            Value::Null
        };
        self.require_session_identity(&snapshot)?;
        if head.is_none() {
            for failure in ensure_writable_roots(root) {
                (self.on_event)(AgentLoopEvent::RootCreationFailed {
                    root: failure.root,
                    message: failure.error.to_string(),
                });
            }
        }
        let mut turn = self.create_turn(store, &id, &snapshot, false);
        if parent_uuid.is_none() {
            self.pre_turn_compaction(&mut turn, &snapshot, input)?;
        }
        require_no_pending(&snapshot)?;
        turn.round = Some(ExecutionRound::fresh(None)?);
        if parent_uuid.is_none() {
            if turn.head.is_none() {
                turn.append_record(self.header(&turn))?;
            } else if snapshot["skillCatalogSnapshot"].is_null()
                && let Some(skills) = &self.options.skill_catalog_snapshot
            {
                turn.append_record(json!({
                    "role": "system",
                    "content": "Skill catalog frozen for this session.",
                    "metadata": {
                        "kind": "skill-catalog",
                        "skills": skills,
                    },
                }))?;
            }
        }
        let mut user_meta = self.model_metadata();
        if let Some(imgs) = images.filter(|v| !v.is_empty())
            && let Some(obj) = user_meta.as_object_mut()
        {
            obj.insert("images".to_owned(), Value::Array(imgs));
        }
        let user = if let Some(explicit_parent) = parent_uuid {
            let record = turn.record("user", input, user_meta);
            let appended = turn.store.append_at_parent(explicit_parent, record)?;
            turn.head = Some(uuid(&appended).into());
            appended
        } else {
            turn.append("user", input, user_meta)?
        };
        self.prompt_cache.0.remove(&id);
        let result = (|| {
            let user_id = uuid(&user).to_owned();
            turn.checkpoint = self.checkpoint(&turn.id, &user_id)?;
            turn.checkpoint_message_id = turn.checkpoint.as_ref().map(|_| user_id);
            turn.initialize_checkpoint(root)?;
            self.run_loop(&mut turn)
        })();
        if result
            .as_ref()
            .is_err_and(|error| !matches!(error.code, "compact.cancelled" | "loop.compact_blocked"))
        {
            mark_failed_user_turn(root, &mut turn, uuid(&user));
        }
        result
    }

    pub(crate) fn create_turn(
        &mut self,
        store: SessionStore,
        id: &str,
        snapshot: &Value,
        continuing: bool,
    ) -> Turn {
        let mut permission = self.options.permission.clone();
        let recorded: Option<PermissionMode> =
            serde_json::from_value(snapshot["permissionMode"].clone()).ok();
        let (mode, downgraded_from_yolo) = restore_permission_mode(
            recorded,
            self.options.permission_mode_override,
            permission.mode,
            permission.dangerously_skip_permissions,
        );
        permission.mode = mode;
        if !snapshot.is_null() {
            (self.on_event)(AgentLoopEvent::PermissionModeRestored {
                mode,
                downgraded_from_yolo,
            });
        }
        let engine = InstructionEngine::active(self.options.engine);
        let mut tools: Vec<_> = self
            .options
            .tools
            .iter()
            .filter(|tool| {
                !is_instruction_tool(tool.name())
                    && (tool.name() != "shell_exec"
                        || permission.shell_exec_enabled
                        || permission.dangerously_skip_permissions)
            })
            .cloned()
            .collect();
        if engine.is_some_and(|engine| engine != InstructionEngine::Stage) {
            let definitions: Vec<ToolDefinition> =
                serde_json::from_str(instruction_tool_definitions())
                    .expect("bundled instruction schemas");
            tools.extend(definitions);
        }
        let system = self.freeze_turn_system(id, continuing, engine, &tools);
        let history = snapshot["records"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        Turn {
            store,
            id: id.into(),
            head: snapshot["headUuid"].as_str().map(str::to_owned),
            round: ExecutionRound::recover(history),
            checkpoint: None,
            checkpoint_message_id: None,
            permission,
            tools,
            system,
            wire_notifications: Vec::new(),
            compaction_observation: CompactionObservation::from_history(history),
            last_request_estimate: None,
        }
    }

    pub(crate) fn require_session_identity(&self, snapshot: &Value) -> LoopResult<()> {
        if !snapshot.is_null() && snapshot["harness"] != self.harness_identity() {
            return Err(error(
                "loop.harness_mismatch",
                "Session Harness identity does not match the active verified project baseline.",
            ));
        }
        if let Some(engine) = snapshot["engine"].as_str()
            && engine != self.options.engine
        {
            return Err(error(
                "loop.engine_mismatch",
                format!("This session uses engine {engine}."),
            ));
        }
        Ok(())
    }

    pub(crate) fn checkpoint(
        &self,
        id: &str,
        user: &str,
    ) -> LoopResult<Option<FileCheckpointManager>> {
        file_checkpointing_enabled()
            .then(|| FileCheckpointManager::open(self.options.root, id, user))
            .transpose()
    }

    pub(crate) fn turn_context(&self, turn: &Turn) -> TurnContext {
        TurnContext {
            session_id: turn.id.clone(),
            session_path: self
                .options
                .root
                .join(".vesicle/sessions")
                .join(format!("{}.jsonl", turn.id)),
            engine: self.options.engine.into(),
            permission_mode: turn.permission.mode,
            round: turn.round.clone(),
        }
    }

    fn harness_identity(&self) -> Value {
        self.options
            .harness
            .map_or(Value::Null, vesicle_harness::PackIdentity::session_identity)
    }

    fn header(&self, turn: &Turn) -> Value {
        let mut metadata = self.model_metadata();
        metadata["permissionMode"] = json!(turn.permission.mode);
        if self.options.harness.is_some() {
            metadata["harness"] = self.harness_identity();
        }
        if turn.permission.dangerously_skip_permissions {
            metadata["dangerouslySkipPermissions"] = json!(true);
        }
        metadata["profile"] = json!({
            "effectiveModelTools": turn.tools.iter().map(ToolDefinition::name).collect::<Vec<_>>(),
            "stopGates": self.options.stop_gates,
            "validators": self.options.validators,
        });
        if let Some(instructions) = &turn.system.instructions {
            metadata["instructions"] = instructions.clone();
        }
        if let Some(skills) = &self.options.skill_catalog_snapshot {
            metadata["skills"] = skills.clone();
        }
        json!({"role": "system", "content": turn.system.identity, "metadata": metadata})
    }

    pub(crate) fn model_metadata(&self) -> Value {
        json!({
            "engine": self.options.engine,
            "providerId": self.options.model.provider,
            "model": self.options.model.model,
        })
    }

    pub(crate) fn run_loop(&mut self, turn: &mut Turn) -> LoopResult<RunPromptResult> {
        let mut consecutive = 0;
        let mut iteration = 0;
        let mut last_response = None;
        loop {
            let (mut response, delivery) = match self.complete_round(turn, iteration) {
                Err(error) if error.code == "loop.compact_blocked" => {
                    return last_response
                        .map_or(Err(error), |last| Ok(self.finalize_turn(turn, last, None)));
                }
                result => result?,
            };
            let validated = validate_tool_call_arguments(&response.tool_calls);
            response.tool_calls = validated.replayable;
            let assistant = self.record_assistant(turn, &response, &validated.malformed);
            if let (Some(manager), Some(delivery)) = (self.executor.process_manager(), delivery) {
                if assistant.is_ok() {
                    manager.mark_notified(&delivery.wire_only_task_ids)
                } else {
                    manager.reset_notified(&delivery.task_ids)
                }
                .map_err(|message| error("process.store_failed", message))?;
            }
            let assistant = assistant?;
            (self.on_event)(AgentLoopEvent::AssistantResponse {
                content: response.content.clone(),
                reasoning_content: response.reasoning_content.clone(),
                tool_calls: response.tool_calls.clone(),
                usage: response.usage.clone().map(Box::new),
                thinking_blocks: response.thinking_blocks.clone(),
                web_search: response.web_search.clone(),
            });
            if response.tool_calls.is_empty() {
                self.track_processes(turn)?;
                return Ok(self.finalize_turn(turn, response, Some(uuid(&assistant).into())));
            }
            let plan = plan_tool_round(
                validated.executable,
                &turn.tools,
                &turn.permission,
                self.shell_resolver,
            );
            let mut host: HashMap<_, _> = plan
                .host_calls
                .into_iter()
                .map(|entry| {
                    let call = match &entry {
                        HostCall::Execute(entry) => &entry.call,
                        HostCall::Unavailable(call) | HostCall::InvalidShell { call, .. } => call,
                    };
                    (call.id.clone(), entry)
                })
                .collect();
            let malformed: HashMap<_, _> = validated
                .malformed
                .iter()
                .map(|entry| (entry.tool_call_id.as_str(), entry))
                .collect();
            let mut failed = false;
            for call in &response.tool_calls {
                if let Some(diagnostic) = malformed.get(call.id.as_str()) {
                    let mut metadata = self.policy_metadata(turn);
                    metadata["reason"] = json!("malformed-tool-arguments");
                    metadata["malformedToolArguments"] = json!(diagnostic);
                    failed |= self.tool_failure(turn, call, "Tool arguments must be a valid JSON object. The tool was not executed. Retry with a smaller valid JSON object.", metadata)?;
                } else if let Some(entry) = host.remove(&call.id) {
                    failed |= self.execute_host_call(turn, entry)?;
                }
            }
            let mut interactions = plan.interactive_calls.into_iter();
            let mut permissions = plan.permission_required_calls.into_iter();
            if let Some(primary) = permissions.next() {
                for call in interactions {
                    self.redirect(turn, &call, true)?;
                }
                return self.pause_permission(
                    turn,
                    primary,
                    permissions.map(|entry| entry.call).collect(),
                );
            }
            if let Some(primary) = interactions.next() {
                for call in interactions {
                    self.redirect(turn, &call, false)?;
                }
                if let Some(result) = self.pause_interaction(turn, &primary)? {
                    return Ok(result);
                }
                failed = true;
            }

            consecutive = if failed { consecutive + 1 } else { 0 };
            if consecutive == MAX_CONSECUTIVE_FAILED_TOOLS {
                turn.advance()?;
                turn.append("system", &format!("Tool loop stopped after {consecutive} consecutive rounds of failing tool results."),
                    json!({"kind": "no-progress-breaker"}))?;
                (self.on_event)(AgentLoopEvent::NoProgressBreaker {
                    consecutive_failures: consecutive,
                });
            }
            if consecutive == MAX_CONSECUTIVE_FAILED_TOOLS || iteration + 1 == MAX_TOOL_ITERATIONS {
                return Ok(self.finalize_turn(turn, response, None));
            }
            if self.compaction_enabled() {
                turn.compaction_observation.update(
                    response
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.context_input_tokens),
                    turn.last_request_estimate.map(|estimate| estimate as f64),
                );
                let messages = self.compaction_messages(turn)?;
                if let Err(error) = self.check_mid_turn_compaction(turn, &messages, false) {
                    return if error.code == "loop.compact_blocked" {
                        Ok(self.finalize_turn(turn, response, None))
                    } else {
                        Err(error)
                    };
                }
            }
            last_response = Some(response);
            turn.advance()?;
            iteration += 1;
        }
    }

    fn complete_round(
        &mut self,
        turn: &mut Turn,
        iteration: usize,
    ) -> LoopResult<(VesicleResponse, Option<BackgroundMaterialization>)> {
        self.track_processes(turn)?;
        let materialized = self
            .executor
            .process_manager()
            .map(|manager| {
                materialize_background_process_notifications(
                    manager,
                    &turn.store,
                    turn.expected_head(),
                    turn.round.as_ref().map(|round| json!(round)),
                )
            })
            .transpose()?;
        if let Some(delivery) = &materialized {
            turn.head = Some(delivery.head_uuid.clone());
        }
        let result = (|| {
            if let (Some(manager), Some(delivery)) =
                (self.executor.process_manager(), &materialized)
            {
                manager
                    .mark_notified(&delivery.task_ids)
                    .map_err(|message| error("process.store_failed", message))?;
            }
            let wire_only = materialized
                .as_ref()
                .and_then(|delivery| delivery.wire_only.as_deref());
            self.send_round(turn, iteration, wire_only)
        })();
        if result.is_err()
            && let (Some(manager), Some(delivery)) =
                (self.executor.process_manager(), &materialized)
        {
            manager
                .reset_notified(&delivery.task_ids)
                .map_err(|message| error("process.store_failed", message))?;
        }
        Ok((result?, materialized))
    }

    fn send_round(
        &mut self,
        turn: &mut Turn,
        iteration: usize,
        wire_only: Option<&str>,
    ) -> LoopResult<VesicleResponse> {
        let mut messages = self.compaction_messages(turn)?;
        if let Some(packet) = wire_only {
            turn.wire_notifications
                .push((messages.len(), packet.into()));
            messages.push(json!({"role": "user", "content": packet}));
        }
        let compacted = self.check_mid_turn_compaction(turn, &messages, true)?;
        if compacted {
            messages = self.compaction_messages(turn)?;
        }
        turn.last_request_estimate = self.auto_compact.as_ref().map(|_| {
            estimate_request_tokens(
                &messages,
                Some(&turn.system.blocks.join("\n\n")),
                &turn.tools,
            )
        });
        if compacted {
            self.check_reloaded_request(
                turn,
                turn.last_request_estimate
                    .expect("compaction is configured"),
            )?;
        }
        let messages: Vec<crate::provider::VesicleMessage> =
            serde_json::from_value(Value::Array(messages))
                .map_err(|err| error("loop.invalid_history", err.to_string()))?;
        let request = VesicleRequest {
            id: &turn.id,
            model: &self.options.model,
            system: &turn.system.blocks,
            messages: &messages,
            tools: &turn.tools,
            generation: self
                .auto_compact
                .as_ref()
                .and_then(|options| options.request_generation()),
        };
        (self.on_event)(AgentLoopEvent::ProviderRequest {
            iteration,
            round: turn.round.clone(),
        });
        let mut barrier = ProviderAttemptCommitBarrier::default();
        let failure = |message| error("loop.provider_failed", message);
        let result = if let Some(stream) = self.provider.stream(&request) {
            stream_response(stream, &mut barrier, self.on_event)
        } else {
            self.provider
                .complete(&request)
                .and_then(|response| barrier.commit(response, None))
        };
        result.map_err(failure)
    }

    fn track_processes(&self, turn: &mut Turn) -> LoopResult<()> {
        if let Some(manager) = self.executor.process_manager() {
            turn.head = Some(track_background_process_completion(
                manager,
                &turn.store,
                turn.expected_head(),
            )?);
        }
        Ok(())
    }

    fn record_assistant(
        &self,
        turn: &mut Turn,
        response: &VesicleResponse,
        malformed: &[crate::arguments::MalformedToolArguments],
    ) -> LoopResult<Value> {
        let mut metadata = json!({
            "engine": self.options.engine, "model": self.options.model.model,
            "providerResponseId": response.id,
        });
        let fields = json!(response);
        for key in [
            "toolCalls",
            "reasoningContent",
            "thinkingBlocks",
            "providerState",
            "webSearch",
            "finishReason",
            "usage",
        ] {
            if let Some(value) = fields.get(key) {
                metadata[key] = value.clone();
            }
        }
        if let Some(estimate) = turn.last_request_estimate {
            metadata["requestEstimateTokens"] = json!(estimate);
        }
        if !malformed.is_empty() {
            metadata["malformedToolArguments"] = json!(malformed);
        }
        turn.append("assistant", &response.content, metadata)
    }

    fn finalize_turn(
        &mut self,
        turn: &mut Turn,
        response: VesicleResponse,
        assistant_record_uuid: Option<String>,
    ) -> RunPromptResult {
        self.prompt_cache.0.remove(&turn.id);
        let validation = match vesicle_validators::validate_content(
            self.options.validators,
            &response.content,
        ) {
            Ok(validation) => validation,
            Err(message) => {
                (self.on_event)(AgentLoopEvent::ValidationRecordFailed { message });
                None
            }
        };
        if let Some(validation) = &validation {
            let record = json!({
                "role": "system", "content": validation.summary(),
                "metadata": {"kind": "validation", "ok": validation.ok},
            });
            if let Err(error) = turn.append_record(record) {
                (self.on_event)(AgentLoopEvent::ValidationRecordFailed {
                    message: error.to_string(),
                });
            }
            (self.on_event)(AgentLoopEvent::Validation { ok: validation.ok });
        }
        RunPromptResult::Complete {
            turn: self.turn_context(turn),
            response: Box::new(response),
            assistant_record_uuid,
            validation,
        }
    }

    pub(crate) fn execute_host_call(
        &mut self,
        turn: &mut Turn,
        entry: HostCall,
    ) -> LoopResult<bool> {
        let mut metadata = self.policy_metadata(turn);
        match entry {
            HostCall::Execute(prepared) => self.execute_prepared(turn, prepared, metadata),
            HostCall::Unavailable(call) => {
                metadata["reason"] = json!("tool-not-in-effective-surface");
                self.tool_failure(turn, &call, &format!("{} is not in the current Engine's effective tool surface. The tool was not executed.", call.name), metadata)
            }
            HostCall::InvalidShell { call, message } => {
                self.tool_failure(turn, &call, &message, metadata)
            }
        }
    }

    pub(crate) fn execute_prepared(
        &mut self,
        turn: &mut Turn,
        prepared: PreparedCall,
        metadata: Value,
    ) -> LoopResult<bool> {
        let call = &prepared.call;
        if is_instruction_tool(&call.name) {
            let Some(engine) = InstructionEngine::active(self.options.engine)
                .filter(|engine| *engine != InstructionEngine::Stage)
            else {
                return self.tool_failure(
                    turn,
                    call,
                    "Instruction tools are unavailable for this Engine.",
                    metadata,
                );
            };
            let (result, event) = turn.with_locked_head(|turn, writer| {
                let executed = execute_instruction_tool(
                    &call.name,
                    &call.arguments,
                    self.instruction_roots(),
                    Some(engine),
                );
                let result = ToolExecutionResult {
                    ok: executed.ok,
                    result: executed.content,
                    file_event: None,
                    process_event: None,
                    web_event: None,
                    mcp_event: None,
                    skill_event: None,
                    agent_event: None,
                    images: None,
                };
                let event = executed.instruction_event;
                writer.append(tool_record(turn, call, &result, metadata, event.as_ref()))?;
                Ok((result, event))
            })?;
            if event.as_ref().is_some_and(|event| {
                event.operation != InstructionOperation::Read
                    && (event.before_sha256.is_some() || event.after_sha256.is_some())
            }) {
                self.refresh_turn_system(&mut turn.system, Some(engine));
            }
            return Ok(self.emit_tool_result(call, result, event));
        }
        let parent_system = turn.system.blocks.join("\n\n");
        let result = if self.executor.is_filesystem_tool(&call.name) {
            let _lock = turn
                .checkpoint
                .as_ref()
                .map(|_| lock_file_history(self.options.root))
                .transpose()?;
            turn.with_locked_head(|turn, writer| {
                let mut hook = turn
                    .checkpoint
                    .as_ref()
                    .map(|checkpoint| LockedCheckpoint { checkpoint, writer });
                let context = ToolExecutionContext {
                    root: self.options.root,
                    session_id: &turn.id,
                    engine: self.options.engine,
                    parent_system_prompt: &parent_system,
                    checkpoint_message_id: turn.checkpoint_message_id.as_deref(),
                    shell_interpreter: &turn.permission.shell_interpreter,
                    shell_plan: prepared.shell_plan.as_ref(),
                    before_mutation: hook.as_mut().map(|hook| hook as &mut dyn PreMutationHook),
                };
                Ok(self.executor.execute(call, context))
            })?
        } else {
            if let Some(process) = process_started(turn, &prepared, &metadata) {
                let _lock = turn
                    .checkpoint
                    .as_ref()
                    .map(|_| lock_file_history(self.options.root))
                    .transpose()?;
                turn.with_locked_head(|turn, writer| {
                    if let Some(checkpoint) = &turn.checkpoint {
                        checkpoint.mark_tainted_locked(writer)?;
                    }
                    writer.append(process)?;
                    Ok(())
                })?;
            }
            let context = ToolExecutionContext {
                root: self.options.root,
                session_id: &turn.id,
                engine: self.options.engine,
                parent_system_prompt: &parent_system,
                checkpoint_message_id: turn.checkpoint_message_id.as_deref(),
                shell_interpreter: &turn.permission.shell_interpreter,
                shell_plan: prepared.shell_plan.as_ref(),
                before_mutation: None,
            };
            let outcome = self.executor.execute(call, context);
            if call.name == "spawn_agent"
                && let Some(msg_id) = turn.checkpoint_message_id.clone()
            {
                sync_child_checkpoint_head(self.options.root, turn, &msg_id)?;
            }
            outcome
        };
        self.record_tool(turn, call, result, metadata)
    }

    fn policy_metadata(&self, turn: &Turn) -> Value {
        let source = if turn.permission.dangerously_skip_permissions {
            PermissionDecisionSource::CliOverride
        } else {
            PermissionDecisionSource::Policy
        };
        json!({"permissionMode": turn.permission.mode, "decisionSource": source})
    }

    pub(crate) fn tool_failure(
        &mut self,
        turn: &mut Turn,
        call: &ToolCall,
        message: &str,
        metadata: Value,
    ) -> LoopResult<bool> {
        self.record_tool(turn, call, ToolExecutionResult::failure(message), metadata)
    }

    fn record_tool(
        &mut self,
        turn: &mut Turn,
        call: &ToolCall,
        result: ToolExecutionResult,
        metadata: Value,
    ) -> LoopResult<bool> {
        turn.append_record(tool_record(turn, call, &result, metadata, None))?;
        Ok(self.emit_tool_result(call, result, None))
    }

    fn emit_tool_result(
        &mut self,
        call: &ToolCall,
        result: ToolExecutionResult,
        instruction_event: Option<InstructionToolEvent>,
    ) -> bool {
        (self.on_event)(AgentLoopEvent::ToolCall {
            name: call.name.clone(),
            call_id: call.id.clone(),
            arguments: call.arguments.clone(),
        });
        (self.on_event)(AgentLoopEvent::ToolResult {
            name: call.name.clone(),
            call_id: call.id.clone(),
            ok: result.ok,
            content: result.result,
            file_event: result.file_event.map(Box::new),
            process_event: result.process_event.map(Box::new),
            web_event: result.web_event.map(Box::new),
            mcp_event: result.mcp_event.map(Box::new),
            skill_event: result.skill_event.map(Box::new),
            agent_event: result.agent_event.map(Box::new),
            instruction_event: instruction_event.map(Box::new),
            images: result.images,
        });
        !result.ok
    }

    pub(crate) fn pause_permission(
        &mut self,
        turn: &mut Turn,
        prepared: PreparedCall,
        remaining_tool_calls: Vec<ToolCall>,
    ) -> LoopResult<RunPromptResult> {
        let call = prepared.call;
        let request = request_for_plan(
            &turn.id,
            &call.id,
            &call.name,
            &call.arguments,
            turn.permission.mode,
            prepared.shell_plan,
        )
        .map_err(|message| error("loop.permission_request_failed", message))?;
        turn.append(
            "system",
            &format!("Permission required for {}.", call.name),
            json!({"kind": "permission-request", "request": request}),
        )?;
        (self.on_event)(AgentLoopEvent::PermissionPending {
            request: Box::new(request.clone()),
        });
        self.remember_turn_system(turn);
        Ok(RunPromptResult::NeedsPermission {
            turn: self.turn_context(turn),
            request: Box::new(request),
            remaining_tool_calls,
        })
    }

    fn redirect(
        &mut self,
        turn: &mut Turn,
        call: &ToolCall,
        permission_pending: bool,
    ) -> LoopResult<()> {
        let (reason, message) = if permission_pending {
            (
                "permission-pending-redirect",
                "A tool permission request is pending. Retry this interactive request after the permission-controlled tool round completes.",
            )
        } else {
            (
                "extra-interactive-redirect",
                "Only one interactive request may be open at a time. The primary request is pending user resolution.",
            )
        };
        record_interaction_failure(turn, call, reason, message)?;
        Ok(())
    }

    fn pause_interaction(
        &mut self,
        turn: &mut Turn,
        call: &ToolCall,
    ) -> LoopResult<Option<RunPromptResult>> {
        let context = self.turn_context(turn);
        let tool_call_id = call.id.clone();
        let invalid = |message| error("loop.invalid_interaction", message);
        let result = match call.name.as_str() {
            "request_confirmation" => {
                let gate = parse_gate_request(call).map_err(invalid)?;
                if !self.options.stop_gates.contains(&gate.gate) {
                    let declared = if self.options.stop_gates.is_empty() {
                        "(none)".into()
                    } else {
                        self.options.stop_gates.join(", ")
                    };
                    record_interaction_failure(
                        turn,
                        call,
                        "undeclared-gate",
                        &format!(
                            "Gate \"{}\" is not declared by engine \"{}\". Declared gates: {declared}.",
                            gate.gate, self.options.engine
                        ),
                    )?;
                    return Ok(None);
                }
                (self.on_event)(AgentLoopEvent::GatePending {
                    gate: gate.gate.clone(),
                });
                RunPromptResult::NeedsUser {
                    turn: context,
                    gate,
                    tool_call_id,
                }
            }
            "ask_user_question" => {
                let question = parse_user_question_request(call).map_err(invalid)?;
                (self.on_event)(AgentLoopEvent::UserQuestionPending {
                    header: question.header.clone(),
                });
                RunPromptResult::NeedsUserQuestion {
                    turn: context,
                    question,
                    tool_call_id,
                }
            }
            "request_engine_switch" => {
                let request = parse_engine_switch_request(call).map_err(invalid)?;
                (self.on_event)(AgentLoopEvent::EngineSwitchPending {
                    target_engine: request.target_engine.clone(),
                });
                RunPromptResult::NeedsEngineSwitch {
                    turn: context,
                    request,
                    tool_call_id,
                }
            }
            _ => unreachable!("planner only classifies interaction tools here"),
        };
        self.remember_turn_system(turn);
        Ok(Some(result))
    }
}

fn tool_record(
    turn: &Turn,
    call: &ToolCall,
    result: &ToolExecutionResult,
    mut metadata: Value,
    instruction_event: Option<&InstructionToolEvent>,
) -> Value {
    metadata["name"] = json!(call.name);
    metadata["toolCallId"] = json!(call.id);
    metadata["ok"] = json!(result.ok);
    if let Some(event) = &result.file_event {
        metadata["fileEvent"] = event.clone();
    }
    if let Some(event) = &result.process_event {
        metadata["processEvent"] = event.clone();
    }
    if let Some(event) = &result.web_event {
        metadata["webEvent"] = event.clone();
    }
    if let Some(event) = &result.mcp_event {
        metadata["mcpEvent"] = event.clone();
    }
    if let Some(event) = &result.skill_event {
        metadata["skillEvent"] = event.clone();
    }
    if let Some(event) = &result.agent_event {
        metadata["kind"] = json!("subagent-result");
        metadata["agentEvent"] = event.clone();
        if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
            metadata["usage"] = usage.clone();
        }
    }
    if let Some(event) = instruction_event {
        metadata["instructionEvent"] = json!(event);
    }
    if let Some(images) = &result.images {
        let persisted: Vec<Value> = images
            .iter()
            .map(|image| {
                let mut copy = image.clone();
                if let Some(obj) = copy.as_object_mut() {
                    obj.remove("data");
                    obj.remove("base64");
                }
                copy
            })
            .collect();
        metadata["images"] = Value::Array(persisted);
    }
    turn.record(
        "tool",
        &json!({"ok": result.ok, "result": result.result}).to_string(),
        metadata,
    )
}

struct LockedCheckpoint<'a, 'store> {
    checkpoint: &'a FileCheckpointManager,
    writer: &'a mut HeadWriter<'store>,
}

impl PreMutationHook for LockedCheckpoint<'_, '_> {
    fn before_mutate(&mut self, paths: &[String]) -> Result<(), String> {
        self.checkpoint
            .track_before_mutation(self.writer, paths)
            .map_err(|failure| failure.to_string())
    }
}

fn process_started(turn: &Turn, prepared: &PreparedCall, decision: &Value) -> Option<Value> {
    let call = &prepared.call;
    if !matches!(call.name.as_str(), "shell_exec" | "run_skill_script") {
        return None;
    }
    let mut metadata = json!({
        "kind": "process-started", "toolCallId": call.id, "toolName": call.name, "checkpointTainted": true,
    });
    if let Some(plan) = &prepared.shell_plan {
        metadata["planHash"] = json!(execution_plan_hash(plan));
    }
    if let Some(approved) = decision["permissionRequestId"].as_str() {
        metadata["requestId"] = json!(approved);
        return Some(turn.record("system", "Approved host process started.", metadata));
    }
    metadata["requestId"] = json!(format!("policy:{}", call.id));
    metadata["permissionMode"] = decision["permissionMode"].clone();
    metadata["decisionSource"] = decision["decisionSource"].clone();
    Some(
        json!({"role": "system", "content": "Policy-approved host process started.", "metadata": metadata}),
    )
}

fn record_interaction_failure(
    turn: &mut Turn,
    call: &ToolCall,
    reason: &str,
    message: &str,
) -> LoopResult<()> {
    turn.append(
        "tool",
        &json!({"ok": false, "result": message}).to_string(),
        json!({
            "name": call.name, "toolCallId": call.id, "ok": false, "reason": reason,
        }),
    )?;
    Ok(())
}

fn stream_response(
    stream: impl Iterator<Item = Result<ProviderStreamEvent, String>>,
    barrier: &mut ProviderAttemptCommitBarrier,
    emit: &mut dyn FnMut(AgentLoopEvent),
) -> Result<VesicleResponse, String> {
    for event in stream {
        match event? {
            ProviderStreamEvent::ContentDelta { delta } => {
                emit(AgentLoopEvent::AssistantDelta { delta })
            }
            ProviderStreamEvent::ReasoningDelta { delta } => {
                emit(AgentLoopEvent::AssistantReasoningDelta { delta })
            }
            ProviderStreamEvent::ToolCallDelta {
                index,
                id,
                name,
                arguments_delta,
            } => {
                emit(AgentLoopEvent::ToolCallDelta {
                    index,
                    id,
                    name,
                    arguments_delta,
                });
            }
            ProviderStreamEvent::AttemptStarted { attempt } => barrier.start(attempt)?,
            ProviderStreamEvent::ToolCallCandidate { attempt, tool_call } => {
                barrier.add_candidate(attempt, tool_call)?
            }
            ProviderStreamEvent::AttemptDiscarded { attempt } => barrier.discard(attempt)?,
            ProviderStreamEvent::Complete { attempt, response } => {
                return barrier.commit(*response, attempt);
            }
        }
    }
    Err("Provider stream ended without a final response.".into())
}

pub(crate) fn lock_agent_loop(root: &Path) -> LoopResult<File> {
    root.canonicalize()
        .and_then(|root| Directory::open(&root))
        .and_then(|directory| directory.child(".vesicle"))
        .map_err(|failure| error("loop.lock_failed", failure.to_string()))?
        .lock_file("agent-loop.lock")
        .map_err(|failure| error("loop.lock_failed", failure))
}

pub(crate) fn require_no_pending(snapshot: &Value) -> LoopResult<()> {
    if has_pending_interaction(snapshot) {
        return Err(error(
            "loop.pending_interaction",
            "Resolve the pending interaction before starting another turn.",
        ));
    }
    Ok(())
}

fn mark_failed_user_turn(root: &Path, turn: &mut Turn, user_uuid: &str) {
    if let Ok(snapshot) = load_session_snapshot(root, &turn.id, SnapshotOptions::default())
        && snapshot["headUuid"].as_str() == turn.head.as_deref()
        && let Some(records) = snapshot["records"].as_array()
        && records
            .iter()
            .rev()
            .find(|record| record["role"] != "system")
            .is_some_and(|record| uuid(record) == user_uuid)
    {
        let _ = turn.append_record(
            json!({"role": "system", "content": "", "metadata": {"kind": "failed-turn"}}),
        );
    }
}

pub(crate) fn active_user(records: &[Value]) -> Option<&str> {
    records
        .iter()
        .rev()
        .find(|record| {
            is_selectable_user_record(record) && record["metadata"]["kind"] != "queued-user-message"
        })
        .map(uuid)
}

pub(crate) fn uuid(record: &Value) -> &str {
    record["uuid"].as_str().expect("normalized record UUID")
}

pub(crate) fn error(code: &'static str, message: impl Into<String>) -> SessionError {
    SessionError::new(code, message)
}

pub(crate) fn merge_metadata(base: &mut Value, extra: Value) {
    let Value::Object(extra) = extra else {
        unreachable!("record metadata must be an object")
    };
    base.as_object_mut().expect("record metadata").extend(extra);
}

pub(crate) fn omit_nulls(metadata: &mut Value) {
    if let Some(fields) = metadata.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
}

/// Advance `turn.head` after `spawn_agent` ONLY when the sole records appended
/// while the child ran are parent `file-history-snapshot` entries for this
/// turn's active checkpoint. Any other concurrent append leaves `turn.head`
/// stale so `append_if_head` still fails closed.
fn sync_child_checkpoint_head(root: &Path, turn: &mut Turn, message_id: &str) -> LoopResult<()> {
    let Some(expected) = turn.head.as_deref() else {
        return Ok(());
    };
    let Some(disk_head) = turn.store.head_uuid()? else {
        return Ok(());
    };
    if disk_head == expected {
        return Ok(());
    }
    let all = load_session_records(root, &turn.id)?;
    let by_uuid: HashMap<&str, &Value> = all
        .iter()
        .filter_map(|record| Some((record["uuid"].as_str()?, record)))
        .collect();
    let mut cursor = disk_head.as_str();
    let mut saw_any = false;
    while cursor != expected {
        let Some(record) = by_uuid.get(cursor) else {
            return Ok(());
        };
        let is_turn_checkpoint = record["role"] == "system"
            && record["metadata"]["kind"] == "file-history-snapshot"
            && record["metadata"]["snapshot"]["messageId"] == message_id;
        if !is_turn_checkpoint {
            return Ok(());
        }
        saw_any = true;
        let Some(parent) = record["parentUuid"].as_str() else {
            return Ok(());
        };
        cursor = parent;
    }
    if saw_any {
        turn.head = Some(disk_head);
    }
    Ok(())
}

pub(crate) fn records(snapshot: &Value) -> &[Value] {
    snapshot["records"].as_array().expect("projected records")
}
