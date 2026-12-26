//! Slash-command registry, argument completion, and typed host dispatch.

pub mod completion;
pub mod dispatch;
pub mod registry;

pub use completion::{
    ArtifactCandidate, CommandArgumentCompletion, CommandCompletionController, CompletionApplyRule,
    CompletionContext, CompletionItems, CompletionKeyOutcome, DynamicCompletionSource, OptionItem,
    PendingDynamicLoad, SessionCandidate, SkillCatalogCandidate, WorkspaceTargetEntry,
    WorkspaceTargetKind, argument_menu_label_budget, clamp_command_menu_selection,
    command_argument_hint, is_hidden_project_name, is_safe_completion_path,
    list_guarded_workspace_targets, load_dynamic_completion_items, match_option_items,
    model_option_items, move_command_menu_selection, provider_option_items, render_argument_menu,
    render_command_menu, resolve_command_argument_completion,
};
pub use dispatch::{
    AgentsAction, CommandInvocation, EffortAction, EffortTarget, EngineAction, HostCommandAction,
    InitCommandArgs, ModelAction, ParsedSlashInput, PermissionsAction, QualityAction,
    ReasoningAction, ResumeAction, SkillAction, ThemeAction, TitleAction, TokenSplit,
    WebSearchAction, parse_agents_args, parse_effort_tier, parse_engine_id,
    parse_host_command_action, parse_init_command_args, parse_permission_mode, parse_quality_args,
    parse_reasoning_display_mode, parse_skill_args, parse_slash_input, parse_stage_args,
    parse_theme_args, parse_title_args, parse_websearch_args, quote_argument, render_engine_list,
    render_model_details, resolve_command, resolve_command_busy_behavior,
    resolve_command_invocation, split_tokens,
};
pub use registry::{
    AFTER_AGENT_LOOP, AFTER_TOOL_ROUND, CommandBusyBehavior, CommandBusyBehaviorResolver,
    CommandCompletionFn, CommandQueueBoundary, CommandSpec, ENGINE_IDS, HELP_TEXT, IMMEDIATE,
    PERMISSION_MODES, REASONING_TIERS, ReasoningDisplayMode, THEME_PREFERENCES, builtin_commands,
    match_commands, permission_mode_str, reasoning_tier_str,
};
