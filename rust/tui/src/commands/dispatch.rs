//! Slash-command parsing, canonical resolution, busy-behavior evaluation, and
//! typed `HostCommandAction` dispatch.

use std::str::FromStr;

use vesicle_config::{
    DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS, MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS,
    MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS, ProviderModel,
};
use vesicle_permissions::PermissionMode;
use vesicle_providers::ReasoningTier;

use crate::theme::{ThemePreference, engine_display_name};

use super::registry::{
    CommandBusyBehavior, CommandSpec, ENGINE_IDS, ReasoningDisplayMode, permission_mode_str,
};

/// Result of splitting a raw slash command line into command token + normalized args.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSlashInput {
    pub name: String,
    pub args: String,
}

/// Resolved command invocation against a registry.
#[derive(Clone, Debug)]
pub struct CommandInvocation<'a> {
    pub raw: String,
    pub name: String,
    pub args: String,
    pub command: Option<&'a CommandSpec>,
}

/// Tokenized arguments with double-quoted segment support and trailing-space awareness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenSplit {
    pub values: Vec<String>,
    pub trailing_space: bool,
}

/// Split `/engine runtime extra` into `{ name: "engine", args: "runtime extra" }`.
pub fn parse_slash_input(raw: &str) -> ParsedSlashInput {
    let body = raw.strip_prefix('/').unwrap_or(raw);
    if body.is_empty() {
        return ParsedSlashInput {
            name: String::new(),
            args: String::new(),
        };
    }
    if body.chars().next().is_some_and(char::is_whitespace) {
        let rest: Vec<&str> = body.split_whitespace().collect();
        return ParsedSlashInput {
            name: String::new(),
            args: rest.join(" "),
        };
    }
    let mut parts = body.split_whitespace();
    let name = parts.next().unwrap_or_default().to_owned();
    let args = parts.collect::<Vec<_>>().join(" ");
    ParsedSlashInput { name, args }
}

/// Find a command in `commands` by canonical name or alias.
pub fn resolve_command<'a>(name: &str, commands: &'a [CommandSpec]) -> Option<&'a CommandSpec> {
    commands
        .iter()
        .find(|cmd| cmd.name == name || cmd.aliases.contains(&name))
}

/// Parse raw slash input and resolve it against `commands`.
pub fn resolve_command_invocation<'a>(
    raw: &str,
    commands: &'a [CommandSpec],
) -> CommandInvocation<'a> {
    let parsed = parse_slash_input(raw);
    let command = resolve_command(&parsed.name, commands);
    CommandInvocation {
        raw: raw.to_owned(),
        name: parsed.name,
        args: parsed.args,
        command,
    }
}

/// Evaluate a command's registered busy-turn behavior for normalized `args`.
pub fn resolve_command_busy_behavior(command: &CommandSpec, args: &str) -> CommandBusyBehavior {
    command.busy_behavior.resolve(args)
}

/// Split an argument string into tokens, keeping double-quoted spans intact
/// (e.g. `"workspace/mira card.md"` -> `workspace/mira card.md`).
pub fn split_tokens(value: &str) -> TokenSplit {
    let trailing_space = value.chars().last().is_some_and(char::is_whitespace);
    let mut values = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut has_token = false;

    for ch in value.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
            has_token = true;
            continue;
        }
        if ch.is_whitespace() && !in_quotes {
            if has_token {
                values.push(std::mem::take(&mut current));
                has_token = false;
            }
            continue;
        }
        current.push(ch);
        has_token = true;
    }
    if has_token {
        values.push(current);
    }

    TokenSplit {
        values,
        trailing_space,
    }
}

/// Double-quote an argument when it contains whitespace.
pub fn quote_argument(value: &str) -> String {
    if value.chars().any(char::is_whitespace) {
        format!("\"{value}\"")
    } else {
        value.to_owned()
    }
}

/// Parse an engine id case-insensitively against `ENGINE_IDS`.
pub fn parse_engine_id(value: &str) -> Option<&'static str> {
    let normalized = value.trim().to_ascii_lowercase();
    ENGINE_IDS
        .iter()
        .copied()
        .find(|candidate| *candidate == normalized)
}

/// Parsed `/effort` target (`auto` resets to provider default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffortTarget {
    Auto,
    Tier(ReasoningTier),
}

/// Parse `/effort` argument (`auto|unset|default` or a `ReasoningTier`).
pub fn parse_effort_tier(value: &str) -> Option<EffortTarget> {
    let raw = value.trim().to_ascii_lowercase();
    if matches!(raw.as_str(), "auto" | "unset" | "default") {
        return Some(EffortTarget::Auto);
    }
    ReasoningTier::from_str(&raw).ok().map(EffortTarget::Tier)
}

/// Parse `/reasoning` argument including canonical aliases (`off|preview|on`, etc.).
pub fn parse_reasoning_display_mode(value: &str) -> Option<ReasoningDisplayMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "hide" | "hidden" | "off" => Some(ReasoningDisplayMode::Hidden),
        "collapse" | "collapsed" | "fold" | "preview" => Some(ReasoningDisplayMode::Collapsed),
        "expand" | "expanded" | "show" | "on" => Some(ReasoningDisplayMode::Expanded),
        _ => None,
    }
}

/// Parse `/permissions` mode case-insensitively.
pub fn parse_permission_mode(value: &str) -> Option<PermissionMode> {
    match value.trim().to_ascii_uppercase().as_str() {
        "MANUAL" => Some(PermissionMode::Manual),
        "INERTIA" => Some(PermissionMode::Inertia),
        "MOMENTUM" => Some(PermissionMode::Momentum),
        "YOLO" => Some(PermissionMode::Yolo),
        _ => None,
    }
}

/// Parsed `/init` arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitCommandArgs {
    pub force: bool,
    pub notes: Option<String>,
}

/// Parse `/init [--force] [notes]`, rejecting unknown leading `--` options.
pub fn parse_init_command_args(value: &str) -> Result<InitCommandArgs, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(InitCommandArgs {
            force: false,
            notes: None,
        });
    }
    let mut parts = trimmed.split_whitespace();
    let first = parts.next().unwrap_or_default();
    if first == "--force" {
        let rest = parts.collect::<Vec<_>>().join(" ");
        return Ok(InitCommandArgs {
            force: true,
            notes: (!rest.is_empty()).then_some(rest),
        });
    }
    if first.starts_with("--") {
        return Err(format!(
            "Unknown /init option: {first}. Usage: /init [--force] [notes]."
        ));
    }
    Ok(InitCommandArgs {
        force: false,
        notes: Some(trimmed.to_owned()),
    })
}

/// Typed `/model` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelAction {
    OpenPicker,
    /// Single token: either a provider shortcut or active-provider model shorthand,
    /// resolved against the loaded `ProviderRegistry` by the host.
    SelectSingle(String),
    SelectExplicit {
        provider: String,
        model: String,
    },
}

/// Typed `/effort` action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffortAction {
    Status,
    ResetAuto,
    Set(ReasoningTier),
}

/// Typed `/reasoning` action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningAction {
    Status,
    Set(ReasoningDisplayMode),
}

/// Typed `/engine` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineAction {
    List,
    StageRequiresCommand,
    Switch {
        engine: &'static str,
        summary: bool,
        summary_instructions: Option<String>,
    },
}

/// Typed `/title` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TitleAction {
    Show,
    Rename(String),
    Regenerate,
}

/// Typed `/resume` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeAction {
    OpenPicker,
    Target(String),
}

/// Typed `/quality` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QualityAction {
    OpenPicker,
    Status,
    Off,
    ObserveBare,
    RewriteBare,
    ObserveExplicit {
        provider: String,
        model: String,
        timeout_ms: u32,
    },
    RewriteExplicit {
        provider: String,
        model: String,
        timeout_ms: u32,
    },
}

/// Typed `/skill` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillAction {
    OpenPicker,
    Refresh,
    Activate {
        name: String,
        context_only: bool,
        task_text: Option<String>,
    },
}

/// Typed `/theme` action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeAction {
    Status,
    Override(ThemePreference),
    Persist(ThemePreference),
    UnsetProject,
}

/// Typed `/websearch` action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebSearchAction {
    Status,
    Set(bool),
}

/// Typed `/agents` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentsAction {
    List,
    Inspect(String),
    Stop(String),
    Retry,
}

/// Typed `/permissions` action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionsAction {
    Status,
    Set(PermissionMode),
}

/// Strongly-typed host action produced by parsing/dispatching any slash command.
///
/// Slice 8 wires this enum directly into `HostRuntime` so host-only actions
/// (`/model`, `/engine`, `/theme`, `/artifact`, `/rewind`, etc.) never make
/// accidental provider calls or rely on stringly-typed dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostCommandAction {
    ShowHelp,
    ShowContext,
    ShowInstructions,
    Model(ModelAction),
    Effort(EffortAction),
    Reasoning(ReasoningAction),
    Engine(EngineAction),
    Title(TitleAction),
    Compact {
        instructions: Option<String>,
    },
    Init(InitCommandArgs),
    OpenRewindPicker,
    OpenBranchPicker,
    NewSession,
    Resume(ResumeAction),
    Quality(QualityAction),
    Skill(SkillAction),
    Workspace {
        target: Option<String>,
    },
    Artifact {
        target: Option<String>,
    },
    Validate {
        target: String,
    },
    Theme(ThemeAction),
    WebSearch(WebSearchAction),
    Stage {
        character_path: String,
        scenario_path: String,
    },
    SideQuestion {
        question: String,
    },
    Agents(AgentsAction),
    Permissions(PermissionsAction),
    UsageError {
        command: &'static str,
        message: String,
    },
    UnknownCommand {
        name: String,
        raw: String,
    },
}

impl HostCommandAction {
    /// Returns `true` when this action is purely a local host action that must
    /// never invoke a provider request.
    pub fn is_local_host_action(&self) -> bool {
        !matches!(
            self,
            Self::Compact { .. }
                | Self::Init(_)
                | Self::SideQuestion { .. }
                | Self::Agents(AgentsAction::Retry)
                | Self::Engine(EngineAction::Switch { summary: true, .. })
                | Self::Skill(SkillAction::Activate {
                    context_only: false,
                    ..
                })
        )
    }

    /// Standard transcript notice for `UnknownCommand`.
    pub fn unknown_command_notice(name: &str) -> String {
        let label = if name.is_empty() { "(empty)" } else { name };
        format!("Unknown command: /{label}. Type /help for available commands.")
    }
}

const THEME_USAGE: &str = "Usage: /theme [dark|light|default|auto] [--persist] [--unset-project].\ndefault follows the terminal; auto follows the clock (light 07:00–19:00).";
const WEB_SEARCH_USAGE: &str = "Usage: /websearch [on|off].\nToggles the model's provider-native web search for this session; default comes from the model entry.";
const QUALITY_USAGE: &str = "Usage: /quality [status|off|observe [provider model [timeout-ms]]|rewrite [provider model [timeout-ms]]]. No arguments open guided settings.";
const SKILL_USAGE: &str = "/skill [refresh | name [task|--context-only]]";

/// Parse `/theme` arguments.
pub fn parse_theme_args(args: &str) -> Result<ThemeAction, String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    if tokens.is_empty() {
        return Ok(ThemeAction::Status);
    }
    let persist_count = tokens.iter().filter(|&&t| t == "--persist").count();
    let has_unset = tokens.contains(&"--unset-project");
    let operands: Vec<&str> = tokens
        .iter()
        .copied()
        .filter(|&t| t != "--persist" && t != "--unset-project")
        .collect();

    if has_unset {
        if !operands.is_empty() || persist_count > 0 {
            return Err(THEME_USAGE.to_owned());
        }
        return Ok(ThemeAction::UnsetProject);
    }
    if persist_count > 1 || operands.len() != 1 {
        return Err(THEME_USAGE.to_owned());
    }
    let pref = ThemePreference::parse(operands[0]).ok_or_else(|| THEME_USAGE.to_owned())?;
    if persist_count == 1 {
        Ok(ThemeAction::Persist(pref))
    } else {
        Ok(ThemeAction::Override(pref))
    }
}

/// Parse `/websearch` arguments.
pub fn parse_websearch_args(args: &str) -> Result<WebSearchAction, String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    if tokens.is_empty() {
        return Ok(WebSearchAction::Status);
    }
    if tokens.len() > 1 {
        return Err(WEB_SEARCH_USAGE.to_owned());
    }
    match tokens[0].to_ascii_lowercase().as_str() {
        "on" => Ok(WebSearchAction::Set(true)),
        "off" => Ok(WebSearchAction::Set(false)),
        _ => Err(WEB_SEARCH_USAGE.to_owned()),
    }
}

/// Parse `/quality` arguments, including timeout bounds and removed `confirm` rejection.
pub fn parse_quality_args(args: &str) -> Result<QualityAction, String> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        return Ok(QualityAction::OpenPicker);
    }
    if parts[0] == "status" && parts.len() == 1 {
        return Ok(QualityAction::Status);
    }
    if parts[0] == "confirm" {
        return Err(format!(
            "{QUALITY_USAGE}\nThe /quality confirm step was removed. Selecting Review and revise (or running /quality rewrite) opens one confirmation panel; no second command is needed."
        ));
    }
    if parts[0] == "off" && parts.len() == 1 {
        return Ok(QualityAction::Off);
    }
    let mode = parts[0];
    if mode != "observe" && mode != "rewrite" {
        return Err(QUALITY_USAGE.to_owned());
    }
    if parts.len() == 2 || parts.len() > 4 {
        return Err(QUALITY_USAGE.to_owned());
    }
    if parts.len() == 1 {
        return Ok(if mode == "observe" {
            QualityAction::ObserveBare
        } else {
            QualityAction::RewriteBare
        });
    }
    let timeout_ms = if parts.len() == 4 {
        parse_quality_timeout(parts[3]).ok_or_else(|| {
            format!(
                "Judge timeout must be an integer from {MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS} to {MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS} milliseconds."
            )
        })?
    } else {
        DEFAULT_EXPERIMENTAL_QUALITY_TIMEOUT_MS
    };
    let provider = parts[1].to_owned();
    let model = parts[2].to_owned();
    Ok(if mode == "observe" {
        QualityAction::ObserveExplicit {
            provider,
            model,
            timeout_ms,
        }
    } else {
        QualityAction::RewriteExplicit {
            provider,
            model,
            timeout_ms,
        }
    })
}

fn parse_quality_timeout(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u32 = raw.parse().ok()?;
    (MIN_EXPERIMENTAL_QUALITY_TIMEOUT_MS..=MAX_EXPERIMENTAL_QUALITY_TIMEOUT_MS)
        .contains(&value)
        .then_some(value)
}

/// Parse `/skill` arguments.
pub fn parse_skill_args(args: &str) -> Result<SkillAction, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Ok(SkillAction::OpenPicker);
    }
    let context_only = trimmed.ends_with("--context-only");
    let without_flag = if context_only {
        trimmed
            .strip_suffix("--context-only")
            .unwrap_or(trimmed)
            .trim()
    } else {
        trimmed
    };
    let (name, task_text) = match without_flag.find(' ') {
        Some(idx) => {
            let task = without_flag[idx + 1..].trim();
            (
                &without_flag[..idx],
                (!task.is_empty()).then(|| task.to_owned()),
            )
        }
        None => (without_flag, None),
    };
    if name == "refresh" {
        if context_only || task_text.is_some() {
            return Err(format!("Usage: {SKILL_USAGE}"));
        }
        return Ok(SkillAction::Refresh);
    }
    if name.is_empty() {
        return Err(format!("Usage: {SKILL_USAGE}"));
    }
    Ok(SkillAction::Activate {
        name: name.to_owned(),
        context_only,
        task_text,
    })
}

/// Parse `/title` arguments.
pub fn parse_title_args(args: &str) -> Result<TitleAction, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Ok(TitleAction::Show);
    }
    if trimmed == "regenerate" {
        return Ok(TitleAction::Regenerate);
    }
    if let Some(rest) = trimmed.strip_prefix("rename ") {
        let value = rest.trim();
        if value.is_empty() {
            return Err("Usage: /title rename <text>".to_owned());
        }
        return Ok(TitleAction::Rename(value.to_owned()));
    }
    Err("Usage: /title, /title rename <text>, or /title regenerate".to_owned())
}

/// Parse `/agents` arguments matching `src/tui/agent-command.ts`.
pub fn parse_agents_args(args: &str) -> Result<AgentsAction, String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    match tokens.as_slice() {
        [] => Ok(AgentsAction::List),
        ["stop"] => Err("Usage: /agents stop <agent-handle>".to_owned()),
        ["stop", handle] => Ok(AgentsAction::Stop((*handle).to_owned())),
        ["stop", ..] => Err("Usage: /agents stop <agent-handle>".to_owned()),
        ["retry"] => Ok(AgentsAction::Retry),
        [handle] => Ok(AgentsAction::Inspect((*handle).to_owned())),
        _ => Err("Usage: /agents [handle|stop <handle>|retry]".to_owned()),
    }
}

/// Parse `/stage` two-card path arguments using quoted token splitting.
pub fn parse_stage_args(args: &str) -> Result<(String, String), String> {
    let parts = split_tokens(args).values;
    if parts.len() != 2 {
        return Err("Usage: /stage <character-card-path> <scenario-card-path>. Paths are project-relative and must be under an approved readable root.".to_owned());
    }
    Ok((parts[0].clone(), parts[1].clone()))
}

/// Parse a raw slash command into a strongly-typed `HostCommandAction`.
pub fn parse_host_command_action(raw: &str, commands: &[CommandSpec]) -> HostCommandAction {
    let invocation = resolve_command_invocation(raw, commands);
    let Some(command) = invocation.command else {
        return HostCommandAction::UnknownCommand {
            name: invocation.name,
            raw: invocation.raw,
        };
    };
    let args = invocation.args.as_str();
    match command.name {
        "help" => HostCommandAction::ShowHelp,
        "context" => HostCommandAction::ShowContext,
        "instructions" => HostCommandAction::ShowInstructions,
        "model" => parse_model_action(args),
        "effort" => parse_effort_action(args),
        "reasoning" => parse_reasoning_action(args),
        "engine" => parse_engine_action(args),
        "title" => match parse_title_args(args) {
            Ok(action) => HostCommandAction::Title(action),
            Err(message) => HostCommandAction::UsageError {
                command: "title",
                message,
            },
        },
        "compact" => HostCommandAction::Compact {
            instructions: (!args.trim().is_empty()).then(|| args.trim().to_owned()),
        },
        "init" => match parse_init_command_args(args) {
            Ok(parsed) => HostCommandAction::Init(parsed),
            Err(message) => HostCommandAction::UsageError {
                command: "init",
                message,
            },
        },
        "rewind" => HostCommandAction::OpenRewindPicker,
        "branch" => HostCommandAction::OpenBranchPicker,
        "new" => HostCommandAction::NewSession,
        "resume" => {
            let trimmed = args.trim();
            if trimmed.is_empty() {
                HostCommandAction::Resume(ResumeAction::OpenPicker)
            } else {
                HostCommandAction::Resume(ResumeAction::Target(trimmed.to_owned()))
            }
        }
        "quality" => match parse_quality_args(args) {
            Ok(action) => HostCommandAction::Quality(action),
            Err(message) => HostCommandAction::UsageError {
                command: "quality",
                message,
            },
        },
        "skill" => match parse_skill_args(args) {
            Ok(action) => HostCommandAction::Skill(action),
            Err(message) => HostCommandAction::UsageError {
                command: "skill",
                message,
            },
        },
        "workspace" => {
            let target = strip_wrapping_quotes(args.trim());
            HostCommandAction::Workspace {
                target: (!target.is_empty()).then(|| target.to_owned()),
            }
        }
        "artifact" => {
            let trimmed = args.trim();
            HostCommandAction::Artifact {
                target: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
            }
        }
        "validate" => HostCommandAction::Validate {
            target: args.trim().to_owned(),
        },
        "theme" => match parse_theme_args(args) {
            Ok(action) => HostCommandAction::Theme(action),
            Err(message) => HostCommandAction::UsageError {
                command: "theme",
                message,
            },
        },
        "websearch" => match parse_websearch_args(args) {
            Ok(action) => HostCommandAction::WebSearch(action),
            Err(message) => HostCommandAction::UsageError {
                command: "websearch",
                message,
            },
        },
        "stage" => match parse_stage_args(args) {
            Ok((character_path, scenario_path)) => HostCommandAction::Stage {
                character_path,
                scenario_path,
            },
            Err(message) => HostCommandAction::UsageError {
                command: "stage",
                message,
            },
        },
        "btw" => HostCommandAction::SideQuestion {
            question: args.trim().to_owned(),
        },
        "agents" => match parse_agents_args(args) {
            Ok(action) => HostCommandAction::Agents(action),
            Err(message) => HostCommandAction::UsageError {
                command: "agents",
                message,
            },
        },
        "permissions" => parse_permissions_action(args),
        _ => HostCommandAction::UnknownCommand {
            name: invocation.name,
            raw: invocation.raw,
        },
    }
}

fn parse_model_action(args: &str) -> HostCommandAction {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        return HostCommandAction::Model(ModelAction::OpenPicker);
    }
    if parts.len() == 1 {
        return HostCommandAction::Model(ModelAction::SelectSingle(parts[0].to_owned()));
    }
    HostCommandAction::Model(ModelAction::SelectExplicit {
        provider: parts[0].to_owned(),
        model: parts[1..].join(" "),
    })
}

fn parse_effort_action(args: &str) -> HostCommandAction {
    if args.trim().is_empty() {
        return HostCommandAction::Effort(EffortAction::Status);
    }
    match parse_effort_tier(args) {
        Some(EffortTarget::Auto) => HostCommandAction::Effort(EffortAction::ResetAuto),
        Some(EffortTarget::Tier(tier)) => HostCommandAction::Effort(EffortAction::Set(tier)),
        None => HostCommandAction::UsageError {
            command: "effort",
            message: "Usage: /effort off|low|medium|high|xhigh|max|auto".to_owned(),
        },
    }
}

fn parse_reasoning_action(args: &str) -> HostCommandAction {
    if args.trim().is_empty() {
        return HostCommandAction::Reasoning(ReasoningAction::Status);
    }
    match parse_reasoning_display_mode(args) {
        Some(mode) => HostCommandAction::Reasoning(ReasoningAction::Set(mode)),
        None => HostCommandAction::UsageError {
            command: "reasoning",
            message: "Usage: /reasoning hidden|collapsed|expanded".to_owned(),
        },
    }
}

fn parse_engine_action(args: &str) -> HostCommandAction {
    let parts: Vec<&str> = args.split_whitespace().collect();
    if parts.is_empty() {
        return HostCommandAction::Engine(EngineAction::List);
    }
    let Some(engine) = parse_engine_id(parts[0]) else {
        return HostCommandAction::UsageError {
            command: "engine",
            message: format!(
                "Unknown engine \"{args}\". Available: {}. Use /engine <id> [--summary [instructions]].",
                ENGINE_IDS.join(", ")
            ),
        };
    };
    if engine == "stage" {
        return HostCommandAction::Engine(EngineAction::StageRequiresCommand);
    }
    let summary_index = parts.iter().position(|&part| part == "--summary");
    let (summary, summary_instructions) = match summary_index {
        Some(idx) => {
            let notes = parts[idx + 1..].join(" ");
            (true, (!notes.is_empty()).then_some(notes))
        }
        None => (false, None),
    };
    HostCommandAction::Engine(EngineAction::Switch {
        engine,
        summary,
        summary_instructions,
    })
}

fn parse_permissions_action(args: &str) -> HostCommandAction {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return HostCommandAction::Permissions(PermissionsAction::Status);
    }
    match parse_permission_mode(trimmed) {
        Some(mode) => HostCommandAction::Permissions(PermissionsAction::Set(mode)),
        None => {
            let available = super::registry::PERMISSION_MODES
                .iter()
                .map(|m| permission_mode_str(*m))
                .collect::<Vec<_>>()
                .join(", ");
            HostCommandAction::UsageError {
                command: "permissions",
                message: format!("Unknown permission mode \"{args}\". Available: {available}."),
            }
        }
    }
}

fn strip_wrapping_quotes(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(value)
}

/// Render the `/engine` list notice showing the active profile marker.
pub fn render_engine_list(active_engine: &str) -> String {
    let mut lines = vec!["Prism engines:".to_owned()];
    for engine in ENGINE_IDS {
        let marker = if engine == active_engine { "*" } else { " " };
        let desc = match engine {
            "etl" => "material to cards and persona prompts",
            "runtime" => "turn-by-turn interaction logs",
            "evaluate" => "artifact and continuity audits",
            "weaver" => "scene shard drafting",
            "weaver-orch" => "long-form orchestration",
            "dyad" => "two-entity simulation data",
            "stage" => "continuous character-driven narrative",
            _ => "",
        };
        lines.push(format!(
            "{marker} {} ({engine}) - {desc}",
            engine_display_name(engine)
        ));
    }
    lines.push(String::new());
    lines.push("Use /engine <id> to switch a profile for future turns. Start Stage with /stage <character-card-path> <scenario-card-path>.".to_owned());
    lines.join("\n")
}

/// Render concise model generation & capability metadata for completion/picker rows.
pub fn render_model_details(model: &ProviderModel) -> String {
    let mut details = Vec::new();
    if let Some(generation) = model.generation.as_ref() {
        if let Some(temp) = generation.temperature {
            details.push(format!("temp {temp}"));
        }
        if let Some(max_tokens) = generation.max_tokens {
            if max_tokens.fract() == 0.0 {
                details.push(format!("max {}", max_tokens as u64));
            } else {
                details.push(format!("max {max_tokens}"));
            }
        }
    }
    let capabilities: Vec<&str> = model
        .capabilities
        .iter()
        .filter_map(|(name, enabled)| (*enabled).then_some(name.as_str()))
        .collect();
    if !capabilities.is_empty() {
        details.push(format!("cap {}", capabilities.join("/")));
    }
    details.join(", ")
}
