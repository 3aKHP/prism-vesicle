//! Canonical built-in slash-command registry and prefix/substring matcher.
//!
//! Every command explicitly declares its busy-turn scheduling behavior
//! (`CommandBusyBehaviorResolver`, intentionally without `Default`) and its
//! argument completion resolver (`Option<CommandCompletionFn>`, explicit `None`
//! for free-text or argument-less commands).

use std::fmt;

use serde::{Deserialize, Serialize};
use vesicle_permissions::PermissionMode;
use vesicle_providers::ReasoningTier;

use crate::theme::ThemePreference;

use super::completion::{
    CommandArgumentCompletion, CompletionContext, resolve_agents_completion,
    resolve_artifact_completion, resolve_effort_completion, resolve_engine_completion,
    resolve_init_completion, resolve_model_completion, resolve_permissions_completion,
    resolve_quality_completion, resolve_reasoning_completion, resolve_resume_completion,
    resolve_skill_completion, resolve_stage_completion, resolve_theme_completion,
    resolve_title_completion, resolve_validate_completion, resolve_websearch_completion,
    resolve_workspace_completion,
};

/// Canonical Prism engine identifiers in registry order.
pub const ENGINE_IDS: [&str; 7] = [
    "etl",
    "runtime",
    "evaluate",
    "weaver",
    "weaver-orch",
    "dyad",
    "stage",
];

/// Canonical permission modes sourced from `vesicle-permissions`.
pub const PERMISSION_MODES: [PermissionMode; 4] = [
    PermissionMode::Manual,
    PermissionMode::Inertia,
    PermissionMode::Momentum,
    PermissionMode::Yolo,
];

/// Canonical reasoning effort tiers sourced from `vesicle-providers`.
pub const REASONING_TIERS: [ReasoningTier; 6] = [
    ReasoningTier::Off,
    ReasoningTier::Low,
    ReasoningTier::Medium,
    ReasoningTier::High,
    ReasoningTier::Xhigh,
    ReasoningTier::Max,
];

/// Canonical theme preferences sourced from `crate::theme`.
pub const THEME_PREFERENCES: [ThemePreference; 4] = [
    ThemePreference::Dark,
    ThemePreference::Light,
    ThemePreference::Default,
    ThemePreference::Auto,
];

/// Display mode for model reasoning / thinking blocks in the chat transcript.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningDisplayMode {
    Hidden,
    #[default]
    Collapsed,
    Expanded,
}

impl ReasoningDisplayMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::Collapsed => "collapsed",
            Self::Expanded => "expanded",
        }
    }
}

impl fmt::Display for ReasoningDisplayMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Queue execution boundary for commands deferred while the Agent Loop is busy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandQueueBoundary {
    /// Execute after the current complete tool round and before queued user
    /// messages are injected into the next provider request.
    ToolRound,
    /// Execute after the active Agent Loop reaches a terminal or locally
    /// resolved state and the TUI is idle.
    AgentLoop,
}

/// Scheduling behavior for a slash command submitted while the Agent Loop is busy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandBusyBehavior {
    Immediate,
    Queue(CommandQueueBoundary),
    Reject(&'static str),
}

/// Explicit busy-turn scheduling declaration on every command.
/// Deliberately implements no `Default`: adding a command requires a conscious
/// scheduling classification.
#[derive(Clone, Copy)]
pub enum CommandBusyBehaviorResolver {
    Fixed(CommandBusyBehavior),
    Dynamic(fn(&str) -> CommandBusyBehavior),
}

impl fmt::Debug for CommandBusyBehaviorResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fixed(behavior) => f.debug_tuple("Fixed").field(behavior).finish(),
            Self::Dynamic(_) => f.write_str("Dynamic(<fn>)"),
        }
    }
}

impl CommandBusyBehaviorResolver {
    pub fn resolve(self, args: &str) -> CommandBusyBehavior {
        match self {
            Self::Fixed(behavior) => behavior,
            Self::Dynamic(resolver) => resolver(args),
        }
    }
}

/// Signature for a command-owned argument completion resolver.
pub type CommandCompletionFn =
    fn(&str, &dyn CompletionContext) -> Option<CommandArgumentCompletion>;

/// Static metadata and scheduling/completion contracts for one slash command.
#[derive(Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub busy_behavior: CommandBusyBehaviorResolver,
    pub description: &'static str,
    pub usage: Option<&'static str>,
    pub completion: Option<CommandCompletionFn>,
}

impl fmt::Debug for CommandSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandSpec")
            .field("name", &self.name)
            .field("aliases", &self.aliases)
            .field("busy_behavior", &self.busy_behavior)
            .field("description", &self.description)
            .field("usage", &self.usage)
            .field("has_completion", &self.completion.is_some())
            .finish()
    }
}

pub const IMMEDIATE: CommandBusyBehaviorResolver =
    CommandBusyBehaviorResolver::Fixed(CommandBusyBehavior::Immediate);
pub const AFTER_TOOL_ROUND: CommandBusyBehaviorResolver =
    CommandBusyBehaviorResolver::Fixed(CommandBusyBehavior::Queue(CommandQueueBoundary::ToolRound));
pub const AFTER_AGENT_LOOP: CommandBusyBehaviorResolver =
    CommandBusyBehaviorResolver::Fixed(CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop));

fn immediate_when_empty(args: &str) -> CommandBusyBehavior {
    if args.trim().is_empty() {
        CommandBusyBehavior::Immediate
    } else {
        CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop)
    }
}

fn quality_busy_behavior(args: &str) -> CommandBusyBehavior {
    if args.trim() == "status" {
        CommandBusyBehavior::Immediate
    } else {
        CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop)
    }
}

fn skill_busy_behavior(args: &str) -> CommandBusyBehavior {
    let trimmed = args.trim();
    if trimmed.is_empty() || trimmed.ends_with("--context-only") {
        CommandBusyBehavior::Immediate
    } else {
        CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop)
    }
}

fn agents_busy_behavior(args: &str) -> CommandBusyBehavior {
    if args.trim() == "retry" {
        CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop)
    } else {
        CommandBusyBehavior::Immediate
    }
}

/// Complete built-in slash command registry in canonical declaration order.
static BUILTIN_COMMANDS: [CommandSpec; 25] = [
    // Provider commands
    CommandSpec {
        name: "context",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "Show current context window usage",
        usage: Some("/context"),
        completion: None,
    },
    CommandSpec {
        name: "model",
        aliases: &[],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Switch provider/model (no args opens a picker)",
        usage: Some("/model [provider] [model]"),
        completion: Some(resolve_model_completion),
    },
    CommandSpec {
        name: "effort",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Dynamic(immediate_when_empty),
        description: "Set provider thinking effort",
        usage: Some("/effort off|low|medium|high|xhigh|max|auto"),
        completion: Some(resolve_effort_completion),
    },
    CommandSpec {
        name: "reasoning",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "Set reasoning display mode",
        usage: Some("/reasoning hidden|collapsed|expanded"),
        completion: Some(resolve_reasoning_completion),
    },
    // Engine commands
    CommandSpec {
        name: "engine",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Dynamic(immediate_when_empty),
        description: "List or switch the Prism engine for future turns",
        usage: Some("/engine [id]"),
        completion: Some(resolve_engine_completion),
    },
    CommandSpec {
        name: "instructions",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "Show the active Persistent Instructions for this engine",
        usage: Some("/instructions"),
        completion: None,
    },
    // Session commands
    CommandSpec {
        name: "title",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "View, rename, or regenerate the session title",
        usage: Some("/title [rename <text>|regenerate]"),
        completion: Some(resolve_title_completion),
    },
    CommandSpec {
        name: "compact",
        aliases: &[],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Summarize this session and replace old provider context",
        usage: Some("/compact [summary instructions]"),
        completion: None,
    },
    CommandSpec {
        name: "init",
        aliases: &[],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Scan the project and generate a VESICLE.md of persistent instructions",
        usage: Some("/init [--force] [notes]"),
        completion: Some(resolve_init_completion),
    },
    CommandSpec {
        name: "rewind",
        aliases: &["checkpoint"],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Restore code and/or conversation to an earlier point",
        usage: None,
        completion: None,
    },
    CommandSpec {
        name: "branch",
        aliases: &[],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Browse and switch candidate branches at any depth (Ctrl+B)",
        usage: None,
        completion: None,
    },
    CommandSpec {
        name: "new",
        aliases: &[],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Start a fresh session",
        usage: None,
        completion: None,
    },
    CommandSpec {
        name: "resume",
        aliases: &[],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Resume a saved session",
        usage: Some("/resume [n|id]"),
        completion: Some(resolve_resume_completion),
    },
    // Quality command
    CommandSpec {
        name: "quality",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Dynamic(quality_busy_behavior),
        description: "Show or configure the experimental Semantic Judge (no args = guided settings)",
        usage: Some(
            "/quality [status|off|observe [provider model [timeout-ms]]|rewrite [provider model [timeout-ms]]]",
        ),
        completion: Some(resolve_quality_completion),
    },
    // Skill command
    CommandSpec {
        name: "skill",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Dynamic(skill_busy_behavior),
        description: "List, activate, or invoke a Skill",
        usage: Some("/skill [refresh | name [task|--context-only]]"),
        completion: Some(resolve_skill_completion),
    },
    // Workspace commands
    CommandSpec {
        name: "workspace",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "Open the Workspace page, optionally locating a file or directory",
        usage: Some("/workspace [path]"),
        completion: Some(resolve_workspace_completion),
    },
    CommandSpec {
        name: "artifact",
        aliases: &[],
        busy_behavior: AFTER_TOOL_ROUND,
        description: "Open artifacts in the Workspace page (no args = latest)",
        usage: Some("/artifact [n|path]"),
        completion: Some(resolve_artifact_completion),
    },
    CommandSpec {
        name: "validate",
        aliases: &[],
        busy_behavior: AFTER_TOOL_ROUND,
        description: "Validate an artifact file",
        usage: Some("/validate <n|path>"),
        completion: Some(resolve_validate_completion),
    },
    // Theme command
    CommandSpec {
        name: "theme",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "Show or set the colour theme",
        usage: Some("/theme [dark|light|default|auto] [--persist] [--unset-project]"),
        completion: Some(resolve_theme_completion),
    },
    // Web search command
    CommandSpec {
        name: "websearch",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Dynamic(immediate_when_empty),
        description: "Show or toggle built-in web search",
        usage: Some("/websearch [on|off]"),
        completion: Some(resolve_websearch_completion),
    },
    // Agents / Stage / Side question commands
    CommandSpec {
        name: "stage",
        aliases: &[],
        busy_behavior: AFTER_AGENT_LOOP,
        description: "Start a new Stage narrative session from two cards",
        usage: Some("/stage <character-card-path> <scenario-card-path>"),
        completion: Some(resolve_stage_completion),
    },
    CommandSpec {
        name: "btw",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "Ask a temporary question about the current conversation",
        usage: Some("/btw <question>"),
        completion: None,
    },
    CommandSpec {
        name: "agents",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Dynamic(agents_busy_behavior),
        description: "List Agent Profiles and current SubAgents",
        usage: Some("/agents [handle|stop <handle>|retry]"),
        completion: Some(resolve_agents_completion),
    },
    // Permissions command
    CommandSpec {
        name: "permissions",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Dynamic(immediate_when_empty),
        description: "Show or change the tool approval mode",
        usage: Some("/permissions [MANUAL|INERTIA|MOMENTUM|YOLO]"),
        completion: Some(resolve_permissions_completion),
    },
    // Help command
    CommandSpec {
        name: "help",
        aliases: &[],
        busy_behavior: IMMEDIATE,
        description: "Show available commands",
        usage: None,
        completion: None,
    },
];

/// Return the canonical built-in slash command registry.
pub fn builtin_commands() -> &'static [CommandSpec] {
    &BUILTIN_COMMANDS
}

/// Static help summary printed by `/help`.
pub const HELP_TEXT: &str = "\
Commands:
  /model [provider] [model]  switch provider/model (no args = pick)
  /engine [id] [--summary [notes]] list or switch the Prism engine
  /stage <character-card-path> <scenario-card-path> start a new Stage narrative session
  /compact [notes]  summarize this session and replace old context
  /init [--force] [notes] scan the project and generate a VESICLE.md of persistent instructions
  /context          show current context window usage
  /instructions     show active Persistent Instructions for this engine
  /agents [handle|stop <handle>|retry] list, inspect, interrupt, or retry SubAgent delivery
  /effort <tier>    set thinking effort: off/low/medium/high/xhigh/max/auto
  /reasoning <mode> show reasoning: hidden/collapsed/expanded (aliases: off/preview/on)
  /theme [dark|light|default|auto] show or set the colour theme (default follows the terminal; auto follows the clock)
  /websearch [on|off] show or toggle provider-native built-in web search
  /workspace [path] open the Workspace page, optionally locating a file or directory
  /permissions [mode] show or set MANUAL/INERTIA/MOMENTUM/YOLO tool approval mode
  /quality          show or configure the experimental Semantic Judge (no args = guided settings)
  /artifact [n|path] open artifacts in the Workspace page (no args = latest)
  /validate <n|path> validate an artifact file
  /rewind           restore code and/or conversation
  /branch           browse and switch candidate branches at any depth (Ctrl+B)
  /btw <question>   ask a temporary side question without interrupting the turn
  /skill            list available skills (no args = picker)
  /skill <name> [task] activate a skill and optionally invoke it with a task
  /skill <name> --context-only activate without starting a provider request
  /skill refresh    re-freeze the session Skill catalog at the current installation content
  /resume           list sessions
  /resume <n|id>    resume a session
  /new              start a fresh session
  /title            view title; /title rename <text>; /title regenerate
  /help             show this help";

/// Rank commands matching `query` (prefix-first, preserving declaration order on ties).
///
/// Ranking tiers (lower = shown first):
///   0: exact name
///   1: name prefix
///   2: alias prefix
///   3: name substring
///   4: alias substring
///   5: description substring
pub fn match_commands<'a>(query: &str, commands: &'a [CommandSpec]) -> Vec<&'a CommandSpec> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return commands.iter().collect();
    }
    let mut ranked: Vec<(u8, usize, &'a CommandSpec)> = commands
        .iter()
        .enumerate()
        .filter_map(|(index, cmd)| score_command(&q, cmd).map(|score| (score, index, cmd)))
        .collect();
    ranked.sort_by_key(|(score, index, _)| (*score, *index));
    ranked.into_iter().map(|(_, _, cmd)| cmd).collect()
}

fn score_command(query: &str, cmd: &CommandSpec) -> Option<u8> {
    let name = cmd.name.to_ascii_lowercase();
    if name == query {
        return Some(0);
    }
    if name.starts_with(query) {
        return Some(1);
    }
    if cmd
        .aliases
        .iter()
        .any(|alias| alias.to_ascii_lowercase().starts_with(query))
    {
        return Some(2);
    }
    if name.contains(query) {
        return Some(3);
    }
    if cmd
        .aliases
        .iter()
        .any(|alias| alias.to_ascii_lowercase().contains(query))
    {
        return Some(4);
    }
    if cmd.description.to_ascii_lowercase().contains(query) {
        return Some(5);
    }
    None
}

/// Format a `PermissionMode` using its canonical uppercase token.
pub const fn permission_mode_str(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Manual => "MANUAL",
        PermissionMode::Inertia => "INERTIA",
        PermissionMode::Momentum => "MOMENTUM",
        PermissionMode::Yolo => "YOLO",
    }
}

/// Format a `ReasoningTier` using its canonical lowercase token.
pub const fn reasoning_tier_str(tier: ReasoningTier) -> &'static str {
    match tier {
        ReasoningTier::Off => "off",
        ReasoningTier::Low => "low",
        ReasoningTier::Medium => "medium",
        ReasoningTier::High => "high",
        ReasoningTier::Xhigh => "xhigh",
        ReasoningTier::Max => "max",
    }
}
