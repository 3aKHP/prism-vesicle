//! Host-level SubAgent runtime: profile discovery, Harness Driver delegation
//! contracts, child context bootstrap, concurrency & path ownership, parent
//! permission broker relay, durable child store, idle continuation scheduler,
//! and model-visible control tools.

pub mod child_bootstrap;
pub mod child_provider_round;
pub mod child_run_durability;
pub mod child_runner;
pub mod child_tool_executor;
pub mod driver;
pub mod execution_scheduler;
pub mod handle_allocator;
pub mod manager;
pub mod path_ownership;
pub mod profile;
pub mod scheduler;
pub mod store;
pub mod tool_scope;
pub mod tools;
pub mod types;

pub use child_bootstrap::{
    ChildAgentBootstrap, bootstrap_child_agent, compose_child_system_prompts, context_messages,
    prepare_provider_messages,
};
pub use child_provider_round::run_child_provider_round;
pub use child_runner::run_child_agent;
pub use child_tool_executor::{
    ChildToolContext, ChildToolExecution, agent_tool_progress, execute_child_tool,
};
pub use driver::{
    BUNDLED_HOST_AGENT_IDS, BoundHarnessDelegation, HarnessAdapterError,
    HarnessAdapterErrorCategory, HarnessDelegation, HarnessDelegationDecision,
    HarnessDelegationFailedRun, HarnessDelegationFailureInteraction, HarnessDriverAgent,
    HarnessDriverContract, HarnessDriverEngine, HarnessHostAdapter, HarnessInteraction,
    HarnessInteractionBinding, HarnessInteractionOption, HarnessRuntimeContext, UserQuestionOption,
    UserQuestionRequest, bind_harness_delegation, harness_delegation_failure_decision,
    harness_delegation_failure_interaction, is_bundled_host_agent_id, load_harness_runtime_context,
    normalize_harness_adapter_error, parse_harness_driver_contract, parse_harness_host_adapter,
    validate_harness_delegation_contract,
};
pub use execution_scheduler::{AgentExecutionLease, AgentExecutionScheduler};
pub use handle_allocator::AgentHandleAllocator;
pub use manager::{
    AgentEventSink, AgentManager, AgentManagerOptions, AgentRunFuture, AgentRunner,
    DEFAULT_MAX_CONCURRENT, SpawnedAgent,
};
pub use path_ownership::PathOwnershipTable;
pub use profile::{list_agent_profiles, load_agent_profile, load_agent_system_prompt};
pub use scheduler::{
    AgentContinuationScheduler, AgentDeliveryError, AgentDeliveryFuture, AgentDeliveryResult,
    escape_attribute, escape_text, persist_agent_results_packet, render_agent_result_packet,
};
pub use store::{
    AgentStore, INTERRUPTED_ERROR, legacy_agent_handle, terminal_result_from_metadata,
};
pub use tool_scope::{
    UNSUPPORTED_CHILD_TOOL_NAMES, assert_child_tool_declaration, host_web_tool_definitions,
    is_unsupported_child_tool, resolve_child_tools,
};
pub use tools::{
    AGENT_TOOL_NAMES, agent_terminal_tool_result, agent_tool_definitions, execute_agent_tool,
    is_agent_tool, public_agent_result, sanitize_agent_description,
};
pub use types::{
    AgentAttemptMetadata, AgentCancellation, AgentContextMode, AgentDelegationMetadata,
    AgentExecutionMode, AgentInboxEntry, AgentInboxState, AgentInvocationContext, AgentMetadata,
    AgentModelPolicy, AgentProfile, AgentProfileAsset, AgentRunContext, AgentRunOutput,
    AgentRuntimeEvent, AgentSpec, AgentStatus, AgentTerminalResult, AgentTerminalStatus,
    AgentToolResult, BeforeMutationHook, ChildExtraToolExecutor, ChildProviderFactory,
    MutationHookFn,
};
