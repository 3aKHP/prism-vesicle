//! Unified slash-command and argument completion controller, resolvers, guarded
//! project-relative workspace path enumeration, and Ratatui popup renderers.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};
use vesicle_config::ProviderRegistry;
use vesicle_permissions::PermissionMode;
use vesicle_providers::ReasoningTier;
use vesicle_tools::{
    guarded_fs::{Directory, Kind},
    roots::project_path_root,
};

use crate::{
    format::{pad_display_end, truncate_line},
    theme::{ThemePalette, ThemePreference, engine_display_name},
};

use super::{
    dispatch::{quote_argument, render_model_details, split_tokens},
    registry::{
        CommandSpec, ENGINE_IDS, PERMISSION_MODES, REASONING_TIERS, THEME_PREFERENCES,
        match_commands, permission_mode_str, reasoning_tier_str,
    },
};

const MAX_PROJECT_PATH_ENTRIES: usize = 2000;
const COMMAND_NAME_COLUMN: usize = 14;
const ARGUMENT_LABEL_COLUMN: usize = 22;
const DEFAULT_MAX_VISIBLE: usize = 8;

/// Single option candidate shown in argument completion popups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OptionItem {
    pub id: String,
    pub label: String,
    pub detail: Option<String>,
}

impl OptionItem {
    pub fn new(id: impl Into<String>, label: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            detail,
        }
    }
}

/// Artifact candidate metadata supplied by `CompletionContext`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactCandidate {
    pub path: String,
    pub updated_at: String,
}

/// Resumable session candidate metadata supplied by `CompletionContext`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionCandidate {
    pub session_id: String,
    pub preview: String,
}

/// Workspace path entry kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceTargetKind {
    Dir,
    File,
}

impl WorkspaceTargetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::File => "file",
        }
    }
}

/// Guarded project-relative workspace path candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceTargetEntry {
    pub path: String,
    pub kind: WorkspaceTargetKind,
}

/// Session-frozen Skill catalog entry offered to `/skill` name completion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillCatalogCandidate {
    pub name: String,
    pub scope: String,
    pub description: String,
}

/// Host-owned data sources exposed to command argument completion resolvers.
pub trait CompletionContext {
    fn root_dir(&self) -> &Path;
    fn active_engine(&self) -> &str;
    fn provider_registry(&self) -> Option<&ProviderRegistry>;
    fn active_provider(&self) -> &str;
    fn artifacts(&self) -> Vec<ArtifactCandidate>;
    fn workspace_targets(&self) -> Vec<WorkspaceTargetEntry>;
    fn sessions(&self) -> Vec<SessionCandidate>;
    fn agent_options(&self) -> Vec<OptionItem>;
    fn skill_catalog_entries(&self) -> Vec<SkillCatalogCandidate>;

    /// Guarded Stage card candidates under approved content roots.
    fn stage_card_paths(&self) -> Vec<String> {
        vesicle_stage::list_stage_card_paths(self.root_dir()).unwrap_or_default()
    }
}

/// Dynamic candidate source loaded asynchronously (or synchronously via helper)
/// and cached per `load_key` with stale-generation protection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DynamicCompletionSource {
    Artifacts,
    WorkspaceTargets,
    Sessions,
    Skills,
    StageCards,
}

/// Candidate payload for one resolved argument completion stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionItems {
    Immediate(Vec<OptionItem>),
    Dynamic(DynamicCompletionSource),
}

/// Pure rule describing how selecting an `OptionItem` rebuilds the canonical composer draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionApplyRule {
    None,
    /// Stage 1 of `/model`: providers append a trailing space to open stage 2;
    /// active-provider model shorthand completes terminally to `/model <model>`.
    ModelProviderOrShorthand {
        provider_ids: HashSet<String>,
    },
    ModelForProvider {
        provider_id: String,
    },
    FixedCommand(&'static str),
    EngineId,
    EngineSummary {
        engine: String,
    },
    QualityMode,
    QualityProvider {
        mode: String,
    },
    QualityModel {
        mode: String,
        provider: String,
    },
    AgentsCommand,
    AgentsStop,
    ArtifactCommand(&'static str),
    ResumeSession,
    TitleAction,
    InitOption,
    StageCharacter,
    StageScenario {
        character_path: String,
    },
    SkillName,
    SkillContextOnly {
        name: String,
    },
    WorkspacePath,
    ThemeFirst,
    ThemePersist {
        pref: String,
    },
}

impl CompletionApplyRule {
    pub fn apply(&self, item: &OptionItem) -> String {
        match self {
            Self::None => String::new(),
            Self::ModelProviderOrShorthand { provider_ids } => {
                if provider_ids.contains(&item.id) {
                    format!("/model {} ", item.id)
                } else {
                    format!("/model {}", item.id)
                }
            }
            Self::ModelForProvider { provider_id } => {
                format!("/model {provider_id} {}", item.id)
            }
            Self::FixedCommand(cmd) => format!("/{cmd} {}", item.id),
            Self::EngineId => format!("/engine {}", item.id),
            Self::EngineSummary { engine } => format!("/engine {engine} {} ", item.id),
            Self::QualityMode => {
                if item.id == "status" || item.id == "off" {
                    format!("/quality {}", item.id)
                } else {
                    format!("/quality {} ", item.id)
                }
            }
            Self::QualityProvider { mode } => format!("/quality {mode} {} ", item.id),
            Self::QualityModel { mode, provider } => {
                format!("/quality {mode} {provider} {} ", item.id)
            }
            Self::AgentsCommand => {
                if item.id == "stop" {
                    "/agents stop ".to_owned()
                } else {
                    format!("/agents {}", item.id)
                }
            }
            Self::AgentsStop => format!("/agents stop {}", item.id),
            Self::ArtifactCommand(cmd) => format!("/{cmd} {}", item.id),
            Self::ResumeSession => format!("/resume {}", item.id),
            Self::TitleAction => {
                if item.id == "rename" {
                    "/title rename ".to_owned()
                } else {
                    "/title regenerate".to_owned()
                }
            }
            Self::InitOption => format!("/init {} ", item.id),
            Self::StageCharacter => format!("/stage {} ", quote_argument(&item.id)),
            Self::StageScenario { character_path } => format!(
                "/stage {} {}",
                quote_argument(character_path),
                quote_argument(&item.id)
            ),
            Self::SkillName => format!("/skill {} ", item.id),
            Self::SkillContextOnly { name } => format!("/skill {name} --context-only"),
            Self::WorkspacePath => format!("/workspace {}", quote_argument(&item.id)),
            Self::ThemeFirst => {
                if item.id == "--unset-project" {
                    "/theme --unset-project".to_owned()
                } else {
                    format!("/theme {} ", item.id)
                }
            }
            Self::ThemePersist { pref } => format!("/theme {pref} --persist"),
        }
    }
}

/// Active argument-completion grammar stage returned by a command resolver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandArgumentCompletion {
    /// Stable while only the filter query changes; used to cache and discard stale loads.
    pub source_key: String,
    /// Changes for every editable draft so selection resets predictably to 0.
    pub selection_key: String,
    pub query: String,
    pub hint: String,
    pub items: CompletionItems,
    pub complete_rule: CompletionApplyRule,
}

impl CommandArgumentCompletion {
    pub fn complete(&self, item: &OptionItem) -> String {
        self.complete_rule.apply(item)
    }
}

/// Hidden top-level / path segment names excluded from default workspace completion.
pub fn is_hidden_project_name(name: &str) -> bool {
    name.starts_with('.') || matches!(name, ".git" | ".vesicle" | "node_modules" | "dist")
}

/// Validate that a candidate path is strictly project-relative with no absolute
/// root, drive prefix, `..`, `.`, empty segment, backslash, or NUL byte.
pub fn is_safe_completion_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && project_path_root(path).is_some()
}

/// List bounded, visible project-relative files and directories without following
/// symlinks, rejecting `..` escapes, absolute paths, and symlink targets.
pub fn list_guarded_workspace_targets(
    root_dir: &Path,
    show_hidden: bool,
) -> Vec<WorkspaceTargetEntry> {
    let Ok(project) = root_dir.canonicalize() else {
        return Vec::new();
    };
    let Ok(root) = Directory::open(&project) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    collect_workspace_targets(&root, "", show_hidden, &mut entries);
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    entries
}

fn collect_workspace_targets(
    dir: &Directory,
    prefix: &str,
    show_hidden: bool,
    out: &mut Vec<WorkspaceTargetEntry>,
) {
    if out.len() >= MAX_PROJECT_PATH_ENTRIES {
        return;
    }
    let Ok(mut names) = dir.names() else {
        return;
    };
    names.sort();
    for name in names {
        if out.len() >= MAX_PROJECT_PATH_ENTRIES {
            break;
        }
        if !show_hidden && is_hidden_project_name(&name) {
            continue;
        }
        let Ok(Some(info)) = dir.info(&name) else {
            continue;
        };
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if !is_safe_completion_path(&rel) {
            continue;
        }
        match info.kind {
            Kind::Symlink | Kind::Other => {
                // Never follow or expose symlinks or special files.
                continue;
            }
            Kind::File => {
                out.push(WorkspaceTargetEntry {
                    path: rel,
                    kind: WorkspaceTargetKind::File,
                });
            }
            Kind::Directory => {
                out.push(WorkspaceTargetEntry {
                    path: rel.clone(),
                    kind: WorkspaceTargetKind::Dir,
                });
                if let Ok(child) = dir.child(&name) {
                    collect_workspace_targets(&child, &rel, show_hidden, out);
                }
            }
        }
    }
}

/// Convert provider registry profiles into completion options.
pub fn provider_option_items(registry: &ProviderRegistry) -> Vec<OptionItem> {
    registry
        .providers
        .iter()
        .map(|provider| {
            let suffix = if provider.models.len() == 1 { "" } else { "s" };
            OptionItem::new(
                &provider.id,
                &provider.id,
                Some(format!(
                    "{} · {} model{suffix}",
                    provider.protocol,
                    provider.models.len()
                )),
            )
        })
        .collect()
}

/// Convert a single provider's models into completion options.
pub fn model_option_items(registry: &ProviderRegistry, provider_id: &str) -> Vec<OptionItem> {
    let Some(provider) = registry
        .providers
        .iter()
        .find(|entry| entry.id == provider_id)
    else {
        return Vec::new();
    };
    provider
        .models
        .iter()
        .map(|model| {
            let detail = render_model_details(model);
            OptionItem::new(&model.id, &model.id, (!detail.is_empty()).then_some(detail))
        })
        .collect()
}

/// Prefix-first matcher shared by every argument completion popup.
pub fn match_option_items(query: &str, items: &[OptionItem]) -> Vec<OptionItem> {
    let normalized = query.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return items.to_vec();
    }
    let mut scored: Vec<(u8, usize, &OptionItem)> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| option_score(&normalized, item).map(|score| (score, idx, item)))
        .collect();
    scored.sort_by_key(|(score, idx, _)| (*score, *idx));
    scored
        .into_iter()
        .map(|(_, _, item)| item.clone())
        .collect()
}

fn option_score(query: &str, item: &OptionItem) -> Option<u8> {
    let id = item.id.to_ascii_lowercase();
    let label = item.label.to_ascii_lowercase();
    if id == query || label == query {
        return Some(0);
    }
    if id.starts_with(query) || label.starts_with(query) {
        return Some(1);
    }
    if id.contains(query) || label.contains(query) {
        return Some(2);
    }
    if item
        .detail
        .as_deref()
        .is_some_and(|detail| detail.to_ascii_lowercase().contains(query))
    {
        return Some(3);
    }
    None
}

/// Resolve the canonical command's completion stage for a composer draft,
/// preserving accepted aliases as input while emitting canonical drafts.
pub fn resolve_command_argument_completion(
    draft: &str,
    commands: &[CommandSpec],
    context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let name = extract_command_name(draft)?;
    let command = commands
        .iter()
        .find(|candidate| candidate.name == name || candidate.aliases.contains(&name.as_str()))?;
    let resolver = command.completion?;
    let suffix = &draft[1 + name.len()..];
    let canonical_draft = format!("/{}{suffix}", command.name);
    resolver(&canonical_draft, context)
}

fn extract_command_name(draft: &str) -> Option<String> {
    let rest = draft.strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_ascii_lowercase())
}

fn command_arguments<'a>(value: &'a str, command: &str) -> Option<&'a str> {
    let rest = value.strip_prefix('/')?;
    let (space, ws) = rest.char_indices().find(|(_, ch)| ch.is_whitespace())?;
    if !rest[..space].eq_ignore_ascii_case(command) {
        return None;
    }
    Some(&rest[space + ws.len_utf8()..])
}

fn make_completion(
    source_key: impl Into<String>,
    draft: &str,
    query: impl Into<String>,
    hint: impl Into<String>,
    items: CompletionItems,
    complete_rule: CompletionApplyRule,
) -> CommandArgumentCompletion {
    let source_key = source_key.into();
    let selection_key = format!("{source_key}:{draft}");
    CommandArgumentCompletion {
        source_key,
        selection_key,
        query: query.into(),
        hint: hint.into(),
        items,
        complete_rule,
    }
}

// —— Per-command completion resolvers ——

pub(crate) fn resolve_model_completion(
    value: &str,
    context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let rest = command_arguments(value, "model")?;
    let (stage_provider, provider_id, query) =
        match rest.char_indices().find(|(_, ch)| ch.is_whitespace()) {
            None => (true, None, rest),
            Some((0, _)) => (true, None, rest.trim_start()),
            Some((sep, ws)) => (false, Some(&rest[..sep]), &rest[sep + ws.len_utf8()..]),
        };

    let Some(registry) = context.provider_registry() else {
        let stage_name = if stage_provider { "provider" } else { "model" };
        return Some(make_completion(
            format!("model:{stage_name}"),
            value,
            query,
            "providers",
            CompletionItems::Immediate(Vec::new()),
            CompletionApplyRule::None,
        ));
    };

    if !stage_provider {
        let provider_id = provider_id.expect("provider id present in stage 2");
        return Some(make_completion(
            format!("model:model:{provider_id}"),
            value,
            query,
            format!("models · {provider_id}"),
            CompletionItems::Immediate(model_option_items(registry, provider_id)),
            CompletionApplyRule::ModelForProvider {
                provider_id: provider_id.to_owned(),
            },
        ));
    }

    let providers = provider_option_items(registry);
    let provider_ids: HashSet<String> = providers.iter().map(|p| p.id.clone()).collect();
    let trimmed = query.trim();
    let exact_provider = providers.iter().any(|p| p.id.eq_ignore_ascii_case(trimmed));
    let mut combined = providers;
    if !trimmed.is_empty() && !exact_provider {
        combined.extend(model_option_items(registry, context.active_provider()));
    }
    let hint = if trimmed.is_empty() {
        "providers"
    } else {
        "providers · active-provider models"
    };
    Some(make_completion(
        "model:provider",
        value,
        query,
        hint,
        CompletionItems::Immediate(combined),
        CompletionApplyRule::ModelProviderOrShorthand { provider_ids },
    ))
}

pub(crate) fn resolve_effort_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let query = command_arguments(value, "effort")?;
    let mut items: Vec<OptionItem> = REASONING_TIERS
        .iter()
        .map(|&tier| {
            let label = reasoning_tier_str(tier);
            let detail = match tier {
                ReasoningTier::Off => "Disable provider thinking",
                ReasoningTier::Low => "Low thinking effort",
                ReasoningTier::Medium => "Medium thinking effort",
                ReasoningTier::High => "High thinking effort",
                ReasoningTier::Xhigh => "Extra-high thinking effort",
                ReasoningTier::Max => "Maximum thinking effort",
            };
            OptionItem::new(label, label, Some(detail.to_owned()))
        })
        .collect();
    items.push(OptionItem::new(
        "auto",
        "auto",
        Some("Provider default · aliases: unset, default".to_owned()),
    ));
    Some(make_completion(
        "fixed:effort",
        value,
        query,
        "effort",
        CompletionItems::Immediate(items),
        CompletionApplyRule::FixedCommand("effort"),
    ))
}

pub(crate) fn resolve_reasoning_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let query = command_arguments(value, "reasoning")?;
    let items = vec![
        OptionItem::new(
            "hidden",
            "hidden",
            Some("Hide reasoning · aliases: hide, off".to_owned()),
        ),
        OptionItem::new(
            "collapsed",
            "collapsed",
            Some("Bounded preview · aliases: fold, preview".to_owned()),
        ),
        OptionItem::new(
            "expanded",
            "expanded",
            Some("Show full reasoning · aliases: expand, show, on".to_owned()),
        ),
    ];
    Some(make_completion(
        "fixed:reasoning",
        value,
        query,
        "reasoning",
        CompletionItems::Immediate(items),
        CompletionApplyRule::FixedCommand("reasoning"),
    ))
}

pub(crate) fn resolve_permissions_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let query = command_arguments(value, "permissions")?;
    let items = PERMISSION_MODES
        .iter()
        .map(|&mode| {
            let token = permission_mode_str(mode);
            let detail = match mode {
                PermissionMode::Manual => "Ask before every model-visible tool",
                PermissionMode::Inertia => "Auto-allow observation tools",
                PermissionMode::Momentum => "Auto-allow every tool except shell_exec",
                PermissionMode::Yolo => {
                    "Auto-allow all effective tools · requires two confirmations"
                }
            };
            OptionItem::new(token, token, Some(detail.to_owned()))
        })
        .collect();
    Some(make_completion(
        "fixed:permissions",
        value,
        query,
        "permissions",
        CompletionItems::Immediate(items),
        CompletionApplyRule::FixedCommand("permissions"),
    ))
}

pub(crate) fn resolve_websearch_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let query = command_arguments(value, "websearch")?;
    let items = vec![
        OptionItem::new(
            "on",
            "on",
            Some("Enable for this session · provider-side, no per-call approval".to_owned()),
        ),
        OptionItem::new("off", "off", Some("Disable for this session".to_owned())),
    ];
    Some(make_completion(
        "fixed:websearch",
        value,
        query,
        "websearch",
        CompletionItems::Immediate(items),
        CompletionApplyRule::FixedCommand("websearch"),
    ))
}

pub(crate) fn resolve_engine_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "engine")?;
    let tokens = split_tokens(args);
    if tokens.values.is_empty() || (tokens.values.len() == 1 && !tokens.trailing_space) {
        let items = ENGINE_IDS
            .iter()
            .copied()
            .filter(|&id| id != "stage")
            .map(|id| OptionItem::new(id, id, Some(format!("{} profile", engine_display_name(id)))))
            .collect();
        return Some(make_completion(
            "engine:id",
            value,
            tokens.values.first().cloned().unwrap_or_default(),
            "engines",
            CompletionItems::Immediate(items),
            CompletionApplyRule::EngineId,
        ));
    }
    if (tokens.values.len() == 1 && tokens.trailing_space)
        || (tokens.values.len() == 2 && !tokens.trailing_space)
    {
        return Some(make_completion(
            "engine:summary",
            value,
            tokens.values.get(1).cloned().unwrap_or_default(),
            "engine options",
            CompletionItems::Immediate(vec![OptionItem::new(
                "--summary",
                "--summary",
                Some("Compact context before switching".to_owned()),
            )]),
            CompletionApplyRule::EngineSummary {
                engine: tokens.values[0].clone(),
            },
        ));
    }
    None
}

pub(crate) fn resolve_quality_completion(
    value: &str,
    context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "quality")?;
    let tokens = split_tokens(args);
    let first = tokens.values.first().map(String::as_str);
    let fixed_modes = vec![
        OptionItem::new(
            "status",
            "status",
            Some("Show Semantic Judge settings".to_owned()),
        ),
        OptionItem::new(
            "off",
            "off",
            Some("Disable the Semantic Judge (retains the profile)".to_owned()),
        ),
        OptionItem::new(
            "observe",
            "observe",
            Some("Record advisory Judge findings".to_owned()),
        ),
        OptionItem::new(
            "rewrite",
            "rewrite",
            Some("Review and revise (asks once to confirm)".to_owned()),
        ),
    ];

    if first.is_none() || (!tokens.trailing_space && tokens.values.len() == 1) {
        return Some(make_completion(
            "quality:mode",
            value,
            first.unwrap_or_default(),
            "quality modes",
            CompletionItems::Immediate(fixed_modes),
            CompletionApplyRule::QualityMode,
        ));
    }
    let mode = first?;
    if mode != "observe" && mode != "rewrite" {
        return None;
    }
    let provider = tokens.values.get(1).map(String::as_str);
    let model = tokens.values.get(2).map(String::as_str);
    let registry = context.provider_registry();

    if provider.is_none() || (!tokens.trailing_space && tokens.values.len() == 2) {
        return Some(make_completion(
            format!("quality:{mode}:provider"),
            value,
            provider.unwrap_or_default(),
            "providers",
            CompletionItems::Immediate(registry.map(provider_option_items).unwrap_or_default()),
            CompletionApplyRule::QualityProvider {
                mode: mode.to_owned(),
            },
        ));
    }
    let provider = provider?;
    if model.is_none() || (!tokens.trailing_space && tokens.values.len() == 3) {
        return Some(make_completion(
            format!("quality:{mode}:model:{provider}"),
            value,
            model.unwrap_or_default(),
            format!("models · {provider}"),
            CompletionItems::Immediate(
                registry
                    .map(|reg| model_option_items(reg, provider))
                    .unwrap_or_default(),
            ),
            CompletionApplyRule::QualityModel {
                mode: mode.to_owned(),
                provider: provider.to_owned(),
            },
        ));
    }
    None
}

pub(crate) fn resolve_agents_completion(
    value: &str,
    context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let rest = command_arguments(value, "agents")?;
    let handles = context.agent_options();
    if let Some(stop_query) = rest.strip_prefix("stop ").or_else(|| {
        rest.get(..5)
            .filter(|prefix| prefix.eq_ignore_ascii_case("stop "))
            .map(|_| &rest[5..])
    }) {
        let running = handles
            .into_iter()
            .filter(|item| {
                item.detail
                    .as_deref()
                    .is_some_and(|d| d.starts_with("queued") || d.starts_with("running"))
            })
            .collect();
        return Some(make_completion(
            "agents:stop",
            value,
            stop_query,
            "running agents",
            CompletionItems::Immediate(running),
            CompletionApplyRule::AgentsStop,
        ));
    }
    let mut candidates = vec![
        OptionItem::new(
            "stop",
            "stop",
            Some("Interrupt a running SubAgent".to_owned()),
        ),
        OptionItem::new(
            "retry",
            "retry",
            Some("Retry paused background-result delivery".to_owned()),
        ),
    ];
    candidates.extend(handles);
    Some(make_completion(
        "agents:command",
        value,
        rest,
        "agents",
        CompletionItems::Immediate(candidates),
        CompletionApplyRule::AgentsCommand,
    ))
}

pub(crate) fn resolve_artifact_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    resolve_artifact_like_completion("artifact", value)
}

pub(crate) fn resolve_validate_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    resolve_artifact_like_completion("validate", value)
}

fn resolve_artifact_like_completion(
    cmd: &'static str,
    value: &str,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, cmd)?;
    if args.trim().chars().any(char::is_whitespace) {
        return None;
    }
    Some(make_completion(
        format!("{cmd}:artifacts"),
        value,
        args,
        "artifacts",
        CompletionItems::Dynamic(DynamicCompletionSource::Artifacts),
        CompletionApplyRule::ArtifactCommand(cmd),
    ))
}

pub(crate) fn resolve_resume_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "resume")?;
    if args.trim().chars().any(char::is_whitespace) {
        return None;
    }
    Some(make_completion(
        "resume:sessions",
        value,
        args,
        "resumable sessions",
        CompletionItems::Dynamic(DynamicCompletionSource::Sessions),
        CompletionApplyRule::ResumeSession,
    ))
}

pub(crate) fn resolve_title_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "title")?;
    let tokens = split_tokens(args);
    if tokens.values.len() > 1 || (tokens.values.len() == 1 && tokens.trailing_space) {
        return None;
    }
    let items = vec![
        OptionItem::new(
            "rename",
            "rename",
            Some("Set a user-authored session title".to_owned()),
        ),
        OptionItem::new(
            "regenerate",
            "regenerate",
            Some("Reset automatic title generation attempts".to_owned()),
        ),
    ];
    Some(make_completion(
        "title:action",
        value,
        tokens.values.first().cloned().unwrap_or_default(),
        "title actions",
        CompletionItems::Immediate(items),
        CompletionApplyRule::TitleAction,
    ))
}

pub(crate) fn resolve_init_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "init")?;
    let tokens = split_tokens(args);
    if tokens.values.len() != 1 || tokens.trailing_space || !tokens.values[0].starts_with("--") {
        return None;
    }
    Some(make_completion(
        "init:option",
        value,
        tokens.values[0].clone(),
        "init options",
        CompletionItems::Immediate(vec![OptionItem::new(
            "--force",
            "--force",
            Some("Back up and replace an existing VESICLE.md".to_owned()),
        )]),
        CompletionApplyRule::InitOption,
    ))
}

pub(crate) fn resolve_stage_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "stage")?;
    let tokens = split_tokens(args);
    if tokens.values.len() >= 2 {
        return None;
    }
    let first_path = tokens.values.first().cloned();
    let selecting_second = first_path.is_some() && tokens.trailing_space;
    let (source_key, query, hint, rule) = if selecting_second {
        (
            "stage:scenario",
            String::new(),
            "scenario cards",
            CompletionApplyRule::StageScenario {
                character_path: first_path.unwrap_or_default(),
            },
        )
    } else {
        (
            "stage:character",
            first_path.unwrap_or_default(),
            "character cards",
            CompletionApplyRule::StageCharacter,
        )
    };
    Some(make_completion(
        source_key,
        value,
        query,
        hint,
        CompletionItems::Dynamic(DynamicCompletionSource::StageCards),
        rule,
    ))
}

pub(crate) fn resolve_skill_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "skill")?;
    let tokens = split_tokens(args);

    if tokens.values.is_empty() {
        return Some(make_completion(
            "skill:name",
            value,
            "",
            "skills",
            CompletionItems::Dynamic(DynamicCompletionSource::Skills),
            CompletionApplyRule::SkillName,
        ));
    }
    if tokens.values.len() == 1 && !tokens.trailing_space {
        return Some(make_completion(
            "skill:name",
            value,
            tokens.values[0].clone(),
            "skills",
            CompletionItems::Dynamic(DynamicCompletionSource::Skills),
            CompletionApplyRule::SkillName,
        ));
    }
    // Reserved `refresh` subcommand takes no trailing arguments.
    if tokens.values[0] == "refresh" {
        return None;
    }
    if tokens.values.len() == 1 && tokens.trailing_space {
        return Some(make_completion(
            "skill:option",
            value,
            "",
            "skill options",
            CompletionItems::Immediate(vec![OptionItem::new(
                "--context-only",
                "--context-only",
                Some("Activate without starting a provider request".to_owned()),
            )]),
            CompletionApplyRule::SkillContextOnly {
                name: tokens.values[0].clone(),
            },
        ));
    }
    if tokens.values.len() == 2 && tokens.values[1].starts_with("--") {
        return Some(make_completion(
            "skill:option",
            value,
            tokens.values[1].clone(),
            "skill options",
            CompletionItems::Immediate(vec![OptionItem::new(
                "--context-only",
                "--context-only",
                Some("Activate without starting a provider request".to_owned()),
            )]),
            CompletionApplyRule::SkillContextOnly {
                name: tokens.values[0].clone(),
            },
        ));
    }
    None
}

pub(crate) fn resolve_workspace_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "workspace")?;
    let tokens = split_tokens(args);
    if tokens.values.len() > 1 {
        return None;
    }
    Some(make_completion(
        "workspace:targets",
        value,
        tokens.values.first().cloned().unwrap_or_default(),
        "workspace paths",
        CompletionItems::Dynamic(DynamicCompletionSource::WorkspaceTargets),
        CompletionApplyRule::WorkspacePath,
    ))
}

pub(crate) fn resolve_theme_completion(
    value: &str,
    _context: &dyn CompletionContext,
) -> Option<CommandArgumentCompletion> {
    let args = command_arguments(value, "theme")?;
    let tokens = split_tokens(args);
    let first = tokens.values.first().map(String::as_str);

    if first.is_none() || (tokens.values.len() == 1 && !tokens.trailing_space) {
        let mut items: Vec<OptionItem> = THEME_PREFERENCES
            .iter()
            .map(|&pref| {
                let id = pref.as_str();
                let detail = match pref {
                    ThemePreference::Dark => "Night mode · graphite ground",
                    ThemePreference::Light => "Day mode · locked off-white ground",
                    ThemePreference::Default => "Follow the terminal's own light/dark mode",
                    ThemePreference::Auto => "Time-based · light 07:00–19:00, dark otherwise",
                };
                OptionItem::new(id, id, Some(detail.to_owned()))
            })
            .collect();
        items.push(OptionItem::new(
            "--unset-project",
            "--unset-project",
            Some("Remove the project theme preference".to_owned()),
        ));
        return Some(make_completion(
            "theme:first",
            value,
            first.unwrap_or_default(),
            "theme",
            CompletionItems::Immediate(items),
            CompletionApplyRule::ThemeFirst,
        ));
    }
    let first = first?;
    if first == "--unset-project" {
        return None;
    }
    let pref = ThemePreference::parse(first)?;
    if (tokens.values.len() == 1 && tokens.trailing_space)
        || (tokens.values.len() == 2 && !tokens.trailing_space)
    {
        return Some(make_completion(
            "theme:persist",
            value,
            tokens.values.get(1).cloned().unwrap_or_default(),
            "theme options",
            CompletionItems::Immediate(vec![OptionItem::new(
                "--persist",
                "--persist",
                Some("Save to .vesicle/preferences.yaml".to_owned()),
            )]),
            CompletionApplyRule::ThemePersist {
                pref: pref.as_str().to_owned(),
            },
        ));
    }
    None
}

/// Synchronously materialize items for a dynamic source from `CompletionContext`,
/// applying path-safety filtering for filesystem-backed sources.
pub fn load_dynamic_completion_items(
    source: DynamicCompletionSource,
    context: &dyn CompletionContext,
) -> Vec<OptionItem> {
    match source {
        DynamicCompletionSource::Artifacts => context
            .artifacts()
            .into_iter()
            .enumerate()
            .filter(|(_, entry)| is_safe_completion_path(&entry.path))
            .map(|(index, entry)| {
                OptionItem::new(
                    &entry.path,
                    &entry.path,
                    Some(format!("{} · {}", index + 1, entry.updated_at)),
                )
            })
            .collect(),
        DynamicCompletionSource::WorkspaceTargets => context
            .workspace_targets()
            .into_iter()
            .filter(|entry| is_safe_completion_path(&entry.path))
            .map(|entry| {
                OptionItem::new(
                    &entry.path,
                    &entry.path,
                    Some(entry.kind.as_str().to_owned()),
                )
            })
            .collect(),
        DynamicCompletionSource::Sessions => context
            .sessions()
            .into_iter()
            .enumerate()
            .map(|(index, session)| {
                OptionItem::new(
                    &session.session_id,
                    &session.session_id,
                    Some(format!("{} · {}", index + 1, session.preview)),
                )
            })
            .collect(),
        DynamicCompletionSource::Skills => {
            let mut items = vec![OptionItem::new(
                "refresh",
                "refresh",
                Some(
                    "Re-freeze the session catalog at the current installation content".to_owned(),
                ),
            )];
            items.extend(context.skill_catalog_entries().into_iter().map(|entry| {
                OptionItem::new(
                    &entry.name,
                    &entry.name,
                    Some(format!("[{}] {}", entry.scope, entry.description)),
                )
            }));
            items
        }
        DynamicCompletionSource::StageCards => context
            .stage_card_paths()
            .into_iter()
            .filter(|path| is_safe_completion_path(path))
            .map(|path| OptionItem::new(&path, &path, None))
            .collect(),
    }
}

// —— Selection clamping & controller ——

/// Keep the menu cursor inside the current result set.
pub fn clamp_command_menu_selection(selected: usize, item_count: usize) -> usize {
    if item_count == 0 {
        0
    } else {
        selected.min(item_count - 1)
    }
}

/// Move selection up (`-1`) or down (`1`), clamped to valid bounds.
pub fn move_command_menu_selection(selected: usize, delta: i32, item_count: usize) -> usize {
    if item_count == 0 {
        return 0;
    }
    let next = if delta < 0 {
        selected.saturating_sub(delta.unsigned_abs() as usize)
    } else {
        selected.saturating_add(delta as usize)
    };
    clamp_command_menu_selection(next, item_count)
}

/// Pending async dynamic completion request produced by `CommandCompletionController`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDynamicLoad {
    pub generation: u64,
    pub source_key: String,
    pub load_key: String,
    pub source: DynamicCompletionSource,
}

/// Action returned by `CommandCompletionController::handle_key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompletionKeyOutcome {
    Ignored,
    Handled,
    ApplyDraft(String),
    SubmitCommand(String),
    ClearComposer,
}

/// Unified controller owning both the slash-command popup and the command-argument
/// popup: filtering, selection, `source_key` caching, `selection_key` reset-to-0,
/// stale-generation async load protection, and keyboard navigation.
#[derive(Default)]
pub struct CommandCompletionController {
    command_menu_open: bool,
    command_menu_query: Option<String>,
    command_menu_items: Vec<&'static CommandSpec>,
    command_menu_selected: usize,

    argument_draft: Option<CommandArgumentCompletion>,
    argument_items: Vec<OptionItem>,
    argument_selected: usize,
    previous_selection_key: Option<String>,

    dynamic_cache: HashMap<String, Vec<OptionItem>>,
    loaded_source_key: Option<String>,
    loaded_items: Vec<OptionItem>,
    loading_generation: u64,
    pending_source_key: Option<String>,
}

impl CommandCompletionController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn command_menu_open(&self) -> bool {
        self.command_menu_open
    }

    pub fn command_menu_items(&self) -> &[&'static CommandSpec] {
        &self.command_menu_items
    }

    pub fn command_menu_selected(&self) -> usize {
        self.command_menu_selected
    }

    pub fn argument_menu_open(&self) -> bool {
        self.argument_draft.is_some()
    }

    pub fn argument_draft(&self) -> Option<&CommandArgumentCompletion> {
        self.argument_draft.as_ref()
    }

    pub fn argument_items(&self) -> &[OptionItem] {
        &self.argument_items
    }

    pub fn argument_selected(&self) -> usize {
        self.argument_selected
    }

    pub fn is_popup_open(&self) -> bool {
        self.command_menu_open || self.argument_draft.is_some()
    }

    pub fn loading_generation(&self) -> u64 {
        self.loading_generation
    }

    /// Clear cached dynamic results (e.g. on session switch or explicit refresh).
    pub fn invalidate_dynamic_cache(&mut self) {
        self.dynamic_cache.clear();
        self.loaded_source_key = None;
        self.loaded_items.clear();
        self.pending_source_key = None;
        self.loading_generation = self.loading_generation.wrapping_add(1);
    }

    /// Recompute popup state for `draft`. When a dynamic completion source is not
    /// yet cached, clears stale items, bumps generation, and returns a
    /// `PendingDynamicLoad` handle for the caller to fulfill asynchronously.
    pub fn update_draft(
        &mut self,
        draft: &str,
        commands: &'static [CommandSpec],
        context: &dyn CompletionContext,
    ) -> Option<PendingDynamicLoad> {
        // 1. Slash-command menu (leading `/`, no whitespace yet).
        let open = draft.starts_with('/') && !draft[1..].contains(char::is_whitespace);
        self.command_menu_open = open;
        if open {
            let query = draft[1..].to_owned();
            let query_changed = self.command_menu_query.as_deref() != Some(query.as_str());
            self.command_menu_items = match_commands(&query, commands);
            if query_changed {
                self.command_menu_selected = 0;
            } else {
                self.command_menu_selected = clamp_command_menu_selection(
                    self.command_menu_selected,
                    self.command_menu_items.len(),
                );
            }
            self.command_menu_query = Some(query);
        } else {
            if self.command_menu_query.is_some() {
                self.command_menu_selected = 0;
            }
            self.command_menu_query = None;
            self.command_menu_items.clear();
        }

        // 2. Argument completion menu.
        let resolved = resolve_command_argument_completion(draft, commands, context);
        let next_selection_key = resolved.as_ref().map(|d| d.selection_key.clone());
        let selection_changed = next_selection_key != self.previous_selection_key;
        self.previous_selection_key = next_selection_key;

        let mut pending = None;

        match resolved {
            None => {
                if self.pending_source_key.is_some() || self.loaded_source_key.is_some() {
                    self.loading_generation = self.loading_generation.wrapping_add(1);
                }
                self.argument_draft = None;
                self.argument_items.clear();
                self.loaded_source_key = None;
                self.loaded_items.clear();
                self.pending_source_key = None;
                self.argument_selected = 0;
            }
            Some(arg_draft) => {
                let raw_items = match &arg_draft.items {
                    CompletionItems::Immediate(items) => {
                        if self.pending_source_key.is_some() || self.loaded_source_key.is_some() {
                            self.loading_generation = self.loading_generation.wrapping_add(1);
                            self.loaded_source_key = None;
                            self.loaded_items.clear();
                            self.pending_source_key = None;
                        }
                        items.as_slice()
                    }
                    CompletionItems::Dynamic(source) => {
                        let load_key = dynamic_load_key(&arg_draft.source_key);
                        if let Some(cached) = self.dynamic_cache.get(&load_key) {
                            self.loaded_source_key = Some(arg_draft.source_key.clone());
                            self.loaded_items = cached.clone();
                            self.pending_source_key = None;
                            self.loaded_items.as_slice()
                        } else if self.pending_source_key.as_deref()
                            == Some(arg_draft.source_key.as_str())
                        {
                            // Same stage load already in flight; keep cleared list.
                            &[]
                        } else {
                            self.loading_generation = self.loading_generation.wrapping_add(1);
                            self.loaded_source_key = None;
                            self.loaded_items.clear();
                            self.pending_source_key = Some(arg_draft.source_key.clone());
                            pending = Some(PendingDynamicLoad {
                                generation: self.loading_generation,
                                source_key: arg_draft.source_key.clone(),
                                load_key,
                                source: *source,
                            });
                            &[]
                        }
                    }
                };
                self.argument_items = match_option_items(&arg_draft.query, raw_items);
                self.argument_draft = Some(arg_draft);
                if selection_changed {
                    self.argument_selected = 0;
                } else {
                    self.argument_selected = clamp_command_menu_selection(
                        self.argument_selected,
                        self.argument_items.len(),
                    );
                }
            }
        }

        pending
    }

    /// Synchronous convenience wrapper: calls `update_draft` and immediately
    /// resolves any uncached dynamic source via `context`.
    pub fn update_draft_sync(
        &mut self,
        draft: &str,
        commands: &'static [CommandSpec],
        context: &dyn CompletionContext,
    ) {
        if let Some(pending) = self.update_draft(draft, commands, context) {
            let items = load_dynamic_completion_items(pending.source, context);
            self.complete_dynamic_load(pending.generation, &pending.source_key, items);
        }
    }

    /// Apply an asynchronous dynamic load result. Discards stale results whose
    /// generation or `source_key` no longer match the active stage.
    pub fn complete_dynamic_load(
        &mut self,
        generation: u64,
        source_key: &str,
        items: Vec<OptionItem>,
    ) -> bool {
        if generation != self.loading_generation {
            return false;
        }
        let Some(draft) = self.argument_draft.as_ref() else {
            return false;
        };
        if draft.source_key != source_key {
            return false;
        }
        let load_key = dynamic_load_key(source_key);
        self.dynamic_cache.insert(load_key, items.clone());
        self.loaded_source_key = Some(source_key.to_owned());
        self.loaded_items = items;
        self.pending_source_key = None;
        self.argument_items = match_option_items(&draft.query, &self.loaded_items);
        self.argument_selected =
            clamp_command_menu_selection(self.argument_selected, self.argument_items.len());
        true
    }

    /// Handle keyboard navigation and selection for whichever popup is active.
    pub fn handle_key(&mut self, draft: &str, key: KeyEvent) -> CompletionKeyOutcome {
        if self.command_menu_open {
            return self.handle_command_menu_key(draft, key);
        }
        if self.argument_draft.is_some() {
            return self.handle_argument_menu_key(draft, key);
        }
        CompletionKeyOutcome::Ignored
    }

    fn handle_command_menu_key(&mut self, draft: &str, key: KeyEvent) -> CompletionKeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => {
                self.command_menu_selected = move_command_menu_selection(
                    self.command_menu_selected,
                    -1,
                    self.command_menu_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Char('p' | 'P') if ctrl => {
                self.command_menu_selected = move_command_menu_selection(
                    self.command_menu_selected,
                    -1,
                    self.command_menu_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Down => {
                self.command_menu_selected = move_command_menu_selection(
                    self.command_menu_selected,
                    1,
                    self.command_menu_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Char('n' | 'N') if ctrl => {
                self.command_menu_selected = move_command_menu_selection(
                    self.command_menu_selected,
                    1,
                    self.command_menu_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Tab => {
                if let Some(cmd) = self.command_menu_items.get(self.command_menu_selected) {
                    self.command_menu_selected = 0;
                    CompletionKeyOutcome::ApplyDraft(format!("/{} ", cmd.name))
                } else {
                    CompletionKeyOutcome::Handled
                }
            }
            KeyCode::Enter => {
                let Some(cmd) = self.command_menu_items.get(self.command_menu_selected) else {
                    return CompletionKeyOutcome::Handled;
                };
                let exact = format!("/{}", cmd.name);
                if draft == exact {
                    CompletionKeyOutcome::SubmitCommand(exact)
                } else {
                    self.command_menu_selected = 0;
                    CompletionKeyOutcome::ApplyDraft(format!("{exact} "))
                }
            }
            KeyCode::Esc => {
                self.loading_generation = self.loading_generation.wrapping_add(1);
                CompletionKeyOutcome::ClearComposer
            }
            _ => CompletionKeyOutcome::Ignored,
        }
    }

    fn handle_argument_menu_key(&mut self, draft: &str, key: KeyEvent) -> CompletionKeyOutcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => {
                self.argument_selected = move_command_menu_selection(
                    self.argument_selected,
                    -1,
                    self.argument_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Char('p' | 'P') if ctrl => {
                self.argument_selected = move_command_menu_selection(
                    self.argument_selected,
                    -1,
                    self.argument_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Down => {
                self.argument_selected = move_command_menu_selection(
                    self.argument_selected,
                    1,
                    self.argument_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Char('n' | 'N') if ctrl => {
                self.argument_selected = move_command_menu_selection(
                    self.argument_selected,
                    1,
                    self.argument_items.len(),
                );
                CompletionKeyOutcome::Handled
            }
            KeyCode::Tab => {
                let completed = self
                    .argument_items
                    .get(self.argument_selected)
                    .and_then(|item| self.argument_draft.as_ref().map(|d| d.complete(item)));
                if let Some(value) = completed.filter(|v| !v.is_empty()) {
                    self.argument_selected = 0;
                    CompletionKeyOutcome::ApplyDraft(value)
                } else {
                    CompletionKeyOutcome::Handled
                }
            }
            KeyCode::Enter => {
                let completed = self
                    .argument_items
                    .get(self.argument_selected)
                    .and_then(|item| self.argument_draft.as_ref().map(|d| d.complete(item)));
                let Some(value) = completed.filter(|v| !v.is_empty()) else {
                    return CompletionKeyOutcome::Ignored;
                };
                let executable = value.trim_end();
                if draft == executable {
                    CompletionKeyOutcome::SubmitCommand(executable.to_owned())
                } else {
                    self.argument_selected = 0;
                    CompletionKeyOutcome::ApplyDraft(value)
                }
            }
            KeyCode::Esc => {
                self.loading_generation = self.loading_generation.wrapping_add(1);
                CompletionKeyOutcome::ClearComposer
            }
            _ => CompletionKeyOutcome::Ignored,
        }
    }
}

fn dynamic_load_key(source_key: &str) -> String {
    if source_key.starts_with("stage:") {
        "stage:cards".to_owned()
    } else {
        source_key.to_owned()
    }
}

// —— Ratatui Popup Renderers ——

/// Keep a single-column candidate list readable when it has no per-item detail
/// (such as Stage card paths).
pub fn argument_menu_label_budget(width: usize, has_details: bool) -> usize {
    if has_details {
        ARGUMENT_LABEL_COLUMN
    } else {
        width.saturating_sub(1).max(8)
    }
}

/// Footer hint line rendered beneath the argument completion popup.
pub fn command_argument_hint(hint: Option<&str>) -> String {
    let label = hint.unwrap_or("arguments");
    format!("{label} · ↑/↓ choose · Tab complete · Enter select")
}

fn visible_window_bounds(total: usize, selected: usize, max_rows: usize) -> (usize, usize) {
    let rows = max_rows.max(1);
    if total <= rows {
        return (0, total);
    }
    let half = rows / 2;
    let start = selected.saturating_sub(half).min(total - rows);
    (start, (start + rows).min(total))
}

/// Render the slash-command completion popup into `buf` within `area`.
pub fn render_command_menu(
    area: Rect,
    buf: &mut Buffer,
    commands: &[&CommandSpec],
    selected: usize,
    palette: &ThemePalette,
    max_visible: Option<usize>,
) {
    if area.width == 0 || area.height == 0 || commands.is_empty() {
        return;
    }
    let width = usize::from(area.width);
    let max_rows = max_visible
        .unwrap_or(DEFAULT_MAX_VISIBLE)
        .min(usize::from(area.height));
    let safe_selected = clamp_command_menu_selection(selected, commands.len());
    let (start, end) = visible_window_bounds(commands.len(), safe_selected, max_rows);

    let mut lines = Vec::with_capacity(end - start);
    for (offset, cmd) in commands[start..end].iter().enumerate() {
        let index = start + offset;
        let is_selected = index == safe_selected;
        let marker = if is_selected { ">" } else { " " };
        let padded_name = pad_display_end(
            &truncate_line(&format!("/{}", cmd.name), COMMAND_NAME_COLUMN),
            COMMAND_NAME_COLUMN,
        );
        let desc_budget = width.saturating_sub(COMMAND_NAME_COLUMN + 2);
        let desc = if desc_budget >= 8 {
            truncate_line(cmd.description, desc_budget)
        } else {
            String::new()
        };
        let bold = if is_selected {
            Modifier::BOLD
        } else {
            Modifier::empty()
        };
        let name_fg = if is_selected {
            palette.text_primary
        } else {
            palette.text_secondary
        };
        let desc_fg = if is_selected {
            palette.text_secondary
        } else {
            palette.text_dim
        };
        lines.push(Line::from(vec![
            Span::styled(
                marker,
                Style::default().fg(palette.brand).add_modifier(bold),
            ),
            Span::styled(padded_name, Style::default().fg(name_fg).add_modifier(bold)),
            Span::styled(desc, Style::default().fg(desc_fg)),
        ]));
    }
    Paragraph::new(lines).render(area, buf);
}

/// Render the command-argument completion popup plus its hint line into `buf`.
pub fn render_argument_menu(
    area: Rect,
    buf: &mut Buffer,
    items: &[OptionItem],
    selected: usize,
    hint: Option<&str>,
    palette: &ThemePalette,
    max_visible: Option<usize>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let reserve_hint = area.height >= 2 || items.is_empty();
    let item_rows = if reserve_hint {
        usize::from(area.height).saturating_sub(1)
    } else {
        usize::from(area.height)
    };
    let max_rows = max_visible
        .unwrap_or(DEFAULT_MAX_VISIBLE)
        .min(item_rows.max(1));

    let mut lines = Vec::new();
    if !items.is_empty() && item_rows > 0 {
        let safe_selected = clamp_command_menu_selection(selected, items.len());
        let (start, end) = visible_window_bounds(items.len(), safe_selected, max_rows);
        let has_details = items.iter().any(|item| item.detail.is_some());
        let label_budget = argument_menu_label_budget(width, has_details);
        let detail_budget = width.saturating_sub(label_budget + 2);

        for (offset, item) in items[start..end].iter().enumerate() {
            let index = start + offset;
            let is_selected = index == safe_selected;
            let marker = if is_selected { ">" } else { " " };
            let label = if has_details {
                pad_display_end(&truncate_line(&item.label, label_budget), label_budget)
            } else {
                truncate_line(&item.label, label_budget)
            };
            let detail = match item.detail.as_deref() {
                Some(text) if detail_budget >= 8 => truncate_line(text, detail_budget),
                _ => String::new(),
            };
            let bold = if is_selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            };
            let label_fg = if is_selected {
                palette.text_primary
            } else {
                palette.text_secondary
            };
            let detail_fg = if is_selected {
                palette.text_secondary
            } else {
                palette.text_dim
            };
            lines.push(Line::from(vec![
                Span::styled(
                    marker,
                    Style::default().fg(palette.brand).add_modifier(bold),
                ),
                Span::styled(label, Style::default().fg(label_fg).add_modifier(bold)),
                Span::styled(detail, Style::default().fg(detail_fg)),
            ]));
        }
    }

    if reserve_hint {
        let hint_line = truncate_line(&command_argument_hint(hint), width);
        lines.push(Line::from(Span::styled(
            hint_line,
            Style::default().fg(palette.text_dim),
        )));
    }

    Paragraph::new(lines).render(area, buf);
}
