//! Bounded provider-neutral turns and durable interaction continuations.

pub mod arguments;
mod compaction;
mod continuations;
pub mod events;
pub mod executor;
pub mod interactions;
mod loop_runner;
pub mod planner;
pub mod provider;
mod regenerate;
pub mod types;

pub use compaction::{AutoCompactOptions, SkillReattachFn};
pub use continuations::validate_durable_permission_request;
pub use events::AgentLoopEvent;
pub use loop_runner::{MAX_CONSECUTIVE_FAILED_TOOLS, MAX_TOOL_ITERATIONS};
pub use types::{AgentLoop, LoopOptions, ResolveEngineSwitchResult, RunPromptResult};

mod turn_prompt;
pub use turn_prompt::TurnPromptCache;
