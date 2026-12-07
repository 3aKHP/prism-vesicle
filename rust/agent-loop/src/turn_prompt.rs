use std::collections::HashMap;

use serde_json::Value;
use vesicle_instructions::{
    InstructionEngine, InstructionRoots, compose_project_state_block,
    compose_system_prompt_with_instructions,
};

use crate::{AgentLoop, loop_runner::Turn, provider::ToolDefinition};

/// The live system prompt stays frozen across in-process interaction pauses.
/// A restarted host builds a new snapshot.
#[derive(Default)]
pub struct TurnPromptCache(pub(crate) HashMap<String, TurnSystem>);

#[derive(Clone)]
pub(crate) struct TurnSystem {
    pub blocks: Vec<String>,
    pub identity: String,
    pub instructions: Option<Value>,
    suffix: Vec<String>,
    project_state: String,
}

impl AgentLoop<'_> {
    pub(crate) fn instruction_roots(&self) -> InstructionRoots<'_> {
        InstructionRoots {
            project: self.options.root,
            user: self.options.user_config,
        }
    }

    pub(crate) fn freeze_turn_system(
        &self,
        id: &str,
        continuing: bool,
        engine: Option<InstructionEngine>,
        tools: &[ToolDefinition],
    ) -> TurnSystem {
        if continuing && let Some(cached) = self.prompt_cache.0.get(id) {
            return cached.clone();
        }
        let project_state = if tools.iter().any(|tool| tool.name() == "list_directory") {
            compose_project_state_block(self.options.root, self.executor.assets())
        } else {
            String::new()
        };
        let mut system = TurnSystem {
            blocks: Vec::new(),
            identity: String::new(),
            instructions: None,
            suffix: self.options.system_suffix.clone(),
            project_state,
        };
        self.refresh_turn_system(&mut system, engine);
        system
    }

    pub(crate) fn refresh_turn_system(
        &self,
        system: &mut TurnSystem,
        engine: Option<InstructionEngine>,
    ) {
        let base = self.options.system.join("\n\n");
        let (mut identity, instructions) = match engine {
            Some(engine) => {
                let (prompt, selection) = compose_system_prompt_with_instructions(
                    &base,
                    self.instruction_roots(),
                    engine,
                );
                (prompt, Some(selection.audit_record()))
            }
            None => (base.clone(), None),
        };
        for block in &system.suffix {
            append_context(&mut identity, block);
        }
        system.blocks = if identity == base && system.project_state.is_empty() {
            self.options.system.clone()
        } else {
            let mut live = identity.clone();
            append_context(&mut live, &system.project_state);
            vec![live]
        };
        system.identity = identity;
        system.instructions = instructions;
    }

    pub(crate) fn remember_turn_system(&mut self, turn: &Turn) {
        self.prompt_cache
            .0
            .insert(turn.id.clone(), turn.system.clone());
    }
}

fn append_context(system: &mut String, block: &str) {
    if !block.is_empty() {
        system.push_str("\n\n");
        system.push_str(block);
    }
}
