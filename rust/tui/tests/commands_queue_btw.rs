//! Integration and contract tests for S4 Wave 1 Slice 3:
//! - Canonical slash-command registry, busy-turn classifications, typed dispatch
//! - Unified command & argument completion (`/model` 2-stage + shorthand, guarded paths, async staleness)
//! - Shared FIFO queue, strict command boundary ordering, Escape head takeover, double-press
//! - Turn-focus cursor (`Alt+↑/↓` wrap, `Alt+←/→` guidance, durable record anchors)
//! - `/btw` frozen tool-free side questions, tool-call rejection, independent cancel, 80x24 overlay

use std::{
    fs,
    path::{Path, PathBuf},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};
use serde_json::{Value, json};
use tempfile::TempDir;
use vesicle_agent_loop::provider::{
    MessageRole, ResponseUsage, ToolCall, VesicleMessage, VesicleResponse,
};
use vesicle_config::{ProviderModel, ProviderProfile, ProviderRegistry};
use vesicle_permissions::PermissionMode;
use vesicle_providers::{CancelToken, ReasoningTier};
use vesicle_session::SessionStore;
use vesicle_tui::{
    commands::{
        AgentsAction, ArtifactCandidate, CommandBusyBehavior, CommandBusyBehaviorResolver,
        CommandCompletionController, CommandQueueBoundary, CommandSpec, CompletionContext,
        CompletionKeyOutcome, EffortAction, EngineAction, HostCommandAction, InitCommandArgs,
        ModelAction, OptionItem, PermissionsAction, QualityAction, ReasoningAction,
        ReasoningDisplayMode, ResumeAction, SessionCandidate, SkillAction, SkillCatalogCandidate,
        ThemeAction, TitleAction, WebSearchAction, WorkspaceTargetEntry, WorkspaceTargetKind,
        argument_menu_label_budget, builtin_commands, is_safe_completion_path,
        list_guarded_workspace_targets, match_commands, parse_host_command_action,
        parse_init_command_args, render_argument_menu, render_command_menu,
        resolve_command_argument_completion, resolve_command_busy_behavior,
        resolve_command_invocation,
    },
    queue::{
        CommandScheduler, CommandSubmissionRoute, CtrlCAction, CtrlCExitGuard,
        DOUBLE_PRESS_TIMEOUT_MS, DoublePressGuard, DoublePressResult, InputQueue,
        PromptEscapeAction, PromptEscapeController, QueuedInput, TakeoverFailure,
        TakeoverResolution, busy_composer_placeholder, drain_tool_round_commands,
        esc_interrupt_hint, queued_input_preview_rows, render_queue_preview,
        route_command_submission, take_tool_round_batch,
    },
    side_question::{
        FrozenSideContext, SideQuestionController, SideQuestionError, SideQuestionKeyOutcome,
        SideQuestionOpenOutcome, SideQuestionOverlayView, SideQuestionPhase,
        build_side_question_request, project_side_question_reference, render_side_question_overlay,
        validate_side_question_response,
    },
    theme::{ThemeMode, ThemePalette, ThemePreference},
    turn_focus::{
        CandidateDirection, CandidateSwitchOutcome, FocusDirection, TurnFocusCursor,
        turn_anchors_from_records,
    },
};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl_key(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn sample_registry() -> ProviderRegistry {
    ProviderRegistry {
        default_provider: "alpha".to_owned(),
        default_model: "alpha-chat".to_owned(),
        providers: vec![
            ProviderProfile {
                id: "alpha".to_owned(),
                protocol: "openai-chat-compatible".to_owned(),
                base_url: "https://alpha.example/v1".to_owned(),
                api_key_env: "ALPHA_KEY".to_owned(),
                models: vec![ProviderModel {
                    id: "alpha-chat".to_owned(),
                    ..ProviderModel::default()
                }],
                ..ProviderProfile::default()
            },
            ProviderProfile {
                id: "beta".to_owned(),
                protocol: "openai-responses".to_owned(),
                base_url: "https://beta.example/v1".to_owned(),
                api_key_env: "BETA_KEY".to_owned(),
                models: vec![
                    ProviderModel {
                        id: "beta-reasoner".to_owned(),
                        ..ProviderModel::default()
                    },
                    ProviderModel {
                        id: "beta-fast".to_owned(),
                        ..ProviderModel::default()
                    },
                ],
                ..ProviderProfile::default()
            },
        ],
    }
}

struct StubCompletionContext {
    root_dir: PathBuf,
    registry: Option<ProviderRegistry>,
    active_provider: String,
    artifacts: Vec<ArtifactCandidate>,
    workspace_targets: Vec<WorkspaceTargetEntry>,
    sessions: Vec<SessionCandidate>,
    agents: Vec<OptionItem>,
    skills: Vec<SkillCatalogCandidate>,
    stage_cards: Option<Vec<String>>,
}

impl StubCompletionContext {
    fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            registry: Some(sample_registry()),
            active_provider: "beta".to_owned(),
            artifacts: vec![
                ArtifactCandidate {
                    path: "workspace/cards/mira.md".to_owned(),
                    updated_at: "2026-07-20T00:00:00.000Z".to_owned(),
                },
                ArtifactCandidate {
                    path: "reports/audit.md".to_owned(),
                    updated_at: "2026-07-19T00:00:00.000Z".to_owned(),
                },
            ],
            workspace_targets: vec![
                WorkspaceTargetEntry {
                    path: "workspace/cards/mira.md".to_owned(),
                    kind: WorkspaceTargetKind::File,
                },
                WorkspaceTargetEntry {
                    path: "reports".to_owned(),
                    kind: WorkspaceTargetKind::Dir,
                },
            ],
            sessions: vec![SessionCandidate {
                session_id: "session-current-123".to_owned(),
                preview: "Resume this work".to_owned(),
            }],
            agents: vec![
                OptionItem::new(
                    "explore-1",
                    "explore-1",
                    Some("running · inspect files".to_owned()),
                ),
                OptionItem::new(
                    "audit-2",
                    "audit-2",
                    Some("completed · finished review".to_owned()),
                ),
            ],
            skills: vec![SkillCatalogCandidate {
                name: "alpha-skill".to_owned(),
                scope: "user".to_owned(),
                description: "Frozen winner.".to_owned(),
            }],
            stage_cards: None,
        }
    }
}

impl CompletionContext for StubCompletionContext {
    fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    fn active_engine(&self) -> &str {
        "etl"
    }

    fn provider_registry(&self) -> Option<&ProviderRegistry> {
        self.registry.as_ref()
    }

    fn active_provider(&self) -> &str {
        &self.active_provider
    }

    fn artifacts(&self) -> Vec<ArtifactCandidate> {
        self.artifacts.clone()
    }

    fn workspace_targets(&self) -> Vec<WorkspaceTargetEntry> {
        self.workspace_targets.clone()
    }

    fn sessions(&self) -> Vec<SessionCandidate> {
        self.sessions.clone()
    }

    fn agent_options(&self) -> Vec<OptionItem> {
        self.agents.clone()
    }

    fn skill_catalog_entries(&self) -> Vec<SkillCatalogCandidate> {
        self.skills.clone()
    }

    fn stage_card_paths(&self) -> Vec<String> {
        match &self.stage_cards {
            Some(cards) => cards.clone(),
            None => vesicle_stage::list_stage_card_paths(&self.root_dir).unwrap_or_default(),
        }
    }
}

fn buffer_text(buf: &Buffer) -> String {
    let area = *buf.area();
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut x = area.left();
        while x < area.right() {
            let sym = buf[(x, y)].symbol();
            out.push_str(sym);
            let step = vesicle_tui::format::display_width(sym).max(1) as u16;
            x = x.saturating_add(step);
        }
        out.push('\n');
    }
    out
}

// =========================================================================
// 1. Canonical Registry, Busy Classification & Typed HostCommandAction
// =========================================================================

#[test]
fn builtin_registry_registers_every_command_and_busy_classification() {
    let commands = builtin_commands();
    assert_eq!(commands.len(), 25, "all 25 TS builtin commands must exist");

    let cases: &[(&str, CommandBusyBehavior)] = &[
        ("/context", CommandBusyBehavior::Immediate),
        ("/help", CommandBusyBehavior::Immediate),
        ("/instructions", CommandBusyBehavior::Immediate),
        ("/reasoning expanded", CommandBusyBehavior::Immediate),
        ("/btw what happened?", CommandBusyBehavior::Immediate),
        ("/title", CommandBusyBehavior::Immediate),
        ("/title rename New Title", CommandBusyBehavior::Immediate),
        ("/theme light --persist", CommandBusyBehavior::Immediate),
        (
            "/workspace reports/audit.md",
            CommandBusyBehavior::Immediate,
        ),
        ("/engine", CommandBusyBehavior::Immediate),
        (
            "/engine runtime",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        ("/effort", CommandBusyBehavior::Immediate),
        (
            "/effort high",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        ("/permissions", CommandBusyBehavior::Immediate),
        (
            "/permissions MOMENTUM",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        ("/quality status", CommandBusyBehavior::Immediate),
        (
            "/quality",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/quality off",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        ("/websearch", CommandBusyBehavior::Immediate),
        (
            "/websearch on",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        ("/agents", CommandBusyBehavior::Immediate),
        ("/agents explore-1", CommandBusyBehavior::Immediate),
        ("/agents stop explore-1", CommandBusyBehavior::Immediate),
        (
            "/agents retry",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        ("/skill", CommandBusyBehavior::Immediate),
        (
            "/skill alpha-skill --context-only",
            CommandBusyBehavior::Immediate,
        ),
        (
            "/skill alpha-skill",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/skill refresh",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/artifact 1",
            CommandBusyBehavior::Queue(CommandQueueBoundary::ToolRound),
        ),
        (
            "/validate workspace/a.md",
            CommandBusyBehavior::Queue(CommandQueueBoundary::ToolRound),
        ),
        (
            "/model alpha",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/compact focus on decisions",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/init --force",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/rewind",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/checkpoint",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/branch",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/new",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/resume",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
        (
            "/stage workspace/a.md workspace/b.md",
            CommandBusyBehavior::Queue(CommandQueueBoundary::AgentLoop),
        ),
    ];

    for (raw, expected) in cases {
        let inv = resolve_command_invocation(raw, commands);
        let cmd = inv
            .command
            .unwrap_or_else(|| panic!("expected command for {raw}"));
        assert_eq!(
            resolve_command_busy_behavior(cmd, &inv.args),
            *expected,
            "busy behavior mismatch for {raw}"
        );
    }
}

#[test]
fn command_matcher_ranks_prefix_alias_and_description_preserving_declaration_order() {
    let commands = builtin_commands();

    let exact = match_commands("model", commands);
    assert_eq!(exact[0].name, "model");

    // Alias prefix: "check" resolves to "rewind" via its "checkpoint" alias.
    let alias_hit = match_commands("check", commands);
    assert_eq!(alias_hit[0].name, "rewind");

    // Empty query returns full registry in declaration order.
    let all = match_commands("", commands);
    assert_eq!(all.len(), commands.len());
    assert_eq!(all[0].name, commands[0].name);
    assert_eq!(all[all.len() - 1].name, "help");
}

#[test]
fn typed_host_command_dispatch_parses_grammars_and_classifies_local_actions() {
    let cmds = builtin_commands();

    // Alias resolves canonically and never calls a provider.
    let rewind = parse_host_command_action("/checkpoint", cmds);
    assert_eq!(rewind, HostCommandAction::OpenRewindPicker);
    assert!(rewind.is_local_host_action());

    // Host-only mutations stay strictly local.
    let model = parse_host_command_action("/model alpha alpha-chat", cmds);
    assert_eq!(
        model,
        HostCommandAction::Model(ModelAction::SelectExplicit {
            provider: "alpha".to_owned(),
            model: "alpha-chat".to_owned(),
        })
    );
    assert!(model.is_local_host_action());

    let engine_local = parse_host_command_action("/engine runtime", cmds);
    assert_eq!(
        engine_local,
        HostCommandAction::Engine(EngineAction::Switch {
            engine: "runtime",
            summary: false,
            summary_instructions: None,
        })
    );
    assert!(engine_local.is_local_host_action());

    // Engine switch with --summary invokes compaction (not purely local).
    let engine_summary = parse_host_command_action("/engine runtime --summary keep glossary", cmds);
    assert_eq!(
        engine_summary,
        HostCommandAction::Engine(EngineAction::Switch {
            engine: "runtime",
            summary: true,
            summary_instructions: Some("keep glossary".to_owned()),
        })
    );
    assert!(!engine_summary.is_local_host_action());

    // Stage cannot be entered via /engine stage.
    assert_eq!(
        parse_host_command_action("/engine stage", cmds),
        HostCommandAction::Engine(EngineAction::StageRequiresCommand)
    );

    // /stage preserves quoted paths with spaces.
    assert_eq!(
        parse_host_command_action(
            r#"/stage "workspace/mira card.md" "workspace/scene 1.md""#,
            cmds
        ),
        HostCommandAction::Stage {
            character_path: "workspace/mira card.md".to_owned(),
            scenario_path: "workspace/scene 1.md".to_owned(),
        }
    );

    // /init strict leading --force validation.
    assert_eq!(
        parse_init_command_args("--force refresh rules"),
        Ok(InitCommandArgs {
            force: true,
            notes: Some("refresh rules".to_owned()),
        })
    );
    assert!(parse_init_command_args("--replace").is_err());

    // /theme strict grammar rejects conflicting flags.
    assert_eq!(
        parse_host_command_action("/theme light --persist", cmds),
        HostCommandAction::Theme(ThemeAction::Persist(ThemePreference::Light))
    );
    assert!(matches!(
        parse_host_command_action("/theme --unset-project dark", cmds),
        HostCommandAction::UsageError {
            command: "theme",
            ..
        }
    ));

    // /quality rejects removed confirm subcommand & enforces timeout bounds.
    assert!(matches!(
        parse_host_command_action("/quality confirm alpha alpha-chat", cmds),
        HostCommandAction::UsageError {
            command: "quality",
            ..
        }
    ));
    assert_eq!(
        parse_host_command_action("/quality observe alpha alpha-chat 15000", cmds),
        HostCommandAction::Quality(QualityAction::ObserveExplicit {
            provider: "alpha".to_owned(),
            model: "alpha-chat".to_owned(),
            timeout_ms: 15000,
        })
    );
    assert!(matches!(
        parse_host_command_action("/quality observe alpha alpha-chat 1", cmds),
        HostCommandAction::UsageError {
            command: "quality",
            ..
        }
    ));

    // /skill refresh rejects trailing flags/args.
    assert_eq!(
        parse_host_command_action("/skill refresh", cmds),
        HostCommandAction::Skill(SkillAction::Refresh)
    );
    assert!(matches!(
        parse_host_command_action("/skill refresh --context-only", cmds),
        HostCommandAction::UsageError {
            command: "skill",
            ..
        }
    ));

    // /effort, /reasoning, /permissions, /websearch, /title, /agents, /resume.
    assert_eq!(
        parse_host_command_action("/effort default", cmds),
        HostCommandAction::Effort(EffortAction::ResetAuto)
    );
    assert_eq!(
        parse_host_command_action("/effort xhigh", cmds),
        HostCommandAction::Effort(EffortAction::Set(ReasoningTier::Xhigh))
    );
    assert_eq!(
        parse_host_command_action("/reasoning preview", cmds),
        HostCommandAction::Reasoning(ReasoningAction::Set(ReasoningDisplayMode::Collapsed))
    );
    assert_eq!(
        parse_host_command_action("/permissions inertia", cmds),
        HostCommandAction::Permissions(PermissionsAction::Set(PermissionMode::Inertia))
    );
    assert_eq!(
        parse_host_command_action("/websearch off", cmds),
        HostCommandAction::WebSearch(WebSearchAction::Set(false))
    );
    assert_eq!(
        parse_host_command_action("/title rename Chapter Two", cmds),
        HostCommandAction::Title(TitleAction::Rename("Chapter Two".to_owned()))
    );
    assert_eq!(
        parse_host_command_action("/agents stop explore-1", cmds),
        HostCommandAction::Agents(AgentsAction::Stop("explore-1".to_owned()))
    );
    assert_eq!(
        parse_host_command_action("/resume session-1", cmds),
        HostCommandAction::Resume(ResumeAction::Target("session-1".to_owned()))
    );
    assert_eq!(
        parse_host_command_action("/doesnotexist arg", cmds),
        HostCommandAction::UnknownCommand {
            name: "doesnotexist".to_owned(),
            raw: "/doesnotexist arg".to_owned(),
        }
    );
}

// =========================================================================
// 2. Unified Completion: /model 2-stage + shorthand, guarded paths, staleness
// =========================================================================

#[test]
fn model_completion_supports_two_stage_provider_flow_and_active_provider_shorthand() {
    let dir = TempDir::new().unwrap();
    let ctx = StubCompletionContext::new(dir.path().to_path_buf());
    let cmds = builtin_commands();
    let mut ctrl = CommandCompletionController::new();

    // Stage 1: provider-first, Tab applies trailing space to open stage 2.
    ctrl.update_draft_sync("/model ", cmds, &ctx);
    assert!(ctrl.argument_menu_open());
    let ids: Vec<&str> = ctrl
        .argument_items()
        .iter()
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(ids, vec!["alpha", "beta"]);
    assert_eq!(
        ctrl.handle_key("/model ", key(KeyCode::Tab)),
        CompletionKeyOutcome::ApplyDraft("/model alpha ".to_owned())
    );

    // Stage 2: provider-scoped models; Enter applies then executes when exact.
    ctrl.update_draft_sync("/model alpha ", cmds, &ctx);
    assert_eq!(
        ctrl.argument_items()
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha-chat"]
    );
    assert_eq!(
        ctrl.handle_key("/model alpha ", key(KeyCode::Enter)),
        CompletionKeyOutcome::ApplyDraft("/model alpha alpha-chat".to_owned())
    );
    ctrl.update_draft_sync("/model alpha alpha-chat", cmds, &ctx);
    assert_eq!(
        ctrl.handle_key("/model alpha alpha-chat", key(KeyCode::Enter)),
        CompletionKeyOutcome::SubmitCommand("/model alpha alpha-chat".to_owned())
    );

    // Active-provider shorthand: active provider is "beta", so "beta-r" matches "beta-reasoner".
    ctrl.update_draft_sync("/model beta-r", cmds, &ctx);
    let ids: Vec<&str> = ctrl
        .argument_items()
        .iter()
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(ids, vec!["beta-reasoner"]);
    assert_eq!(
        ctrl.handle_key("/model beta-r", key(KeyCode::Tab)),
        CompletionKeyOutcome::ApplyDraft("/model beta-reasoner".to_owned())
    );

    // Exact provider name suppresses shorthand model mixing:
    // - Tab opens stage 2 with trailing space (`/model alpha `)
    // - Enter on incomplete prefix `/model alp` opens stage 2 (`/model alpha `)
    // - Enter on exact `/model alpha` submits the provider shortcut directly.
    ctrl.update_draft_sync("/model alp", cmds, &ctx);
    assert_eq!(
        ctrl.handle_key("/model alp", key(KeyCode::Enter)),
        CompletionKeyOutcome::ApplyDraft("/model alpha ".to_owned())
    );
    ctrl.update_draft_sync("/model alpha", cmds, &ctx);
    assert_eq!(
        ctrl.argument_items()
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha"]
    );
    assert_eq!(
        ctrl.handle_key("/model alpha", key(KeyCode::Tab)),
        CompletionKeyOutcome::ApplyDraft("/model alpha ".to_owned())
    );
    assert_eq!(
        ctrl.handle_key("/model alpha", key(KeyCode::Enter)),
        CompletionKeyOutcome::SubmitCommand("/model alpha".to_owned())
    );
}

#[test]
fn guarded_workspace_and_stage_completion_rejects_symlinks_dotdot_and_absolute_paths() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join("workspace/cards")).unwrap();
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::create_dir_all(root.join(".git")).unwrap();
    fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(root.join("tmp")).unwrap();
    fs::write(root.join("workspace/cards/mira card.md"), "card").unwrap();
    fs::write(root.join("assets/hidden.md"), "asset").unwrap();
    fs::write(root.join(".git/config"), "git").unwrap();
    fs::write(root.join("node_modules/pkg/index.js"), "js").unwrap();
    fs::write(root.join("tmp/scratch.md"), "scratch").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            root.join("assets/hidden.md"),
            root.join("workspace/linked.md"),
        )
        .unwrap();
    }

    // Pure path validator rejects absolute, traversal, and backslash escapes.
    assert!(!is_safe_completion_path("/etc/passwd"));
    assert!(!is_safe_completion_path("../outside.md"));
    assert!(!is_safe_completion_path("workspace/../secret.md"));
    assert!(!is_safe_completion_path("C:\\Windows\\win.ini"));
    assert!(!is_safe_completion_path(""));
    assert!(is_safe_completion_path("workspace/cards/mira card.md"));

    // Guarded workspace enumerator hides .git/node_modules and skips symlinks.
    let targets = list_guarded_workspace_targets(root, false);
    let paths: Vec<&str> = targets.iter().map(|t| t.path.as_str()).collect();
    assert!(paths.contains(&"workspace/cards/mira card.md"));
    assert!(!paths.iter().any(|p| p.contains("linked.md")));
    assert!(!paths.iter().any(|p| p.starts_with(".git")));
    assert!(!paths.iter().any(|p| p.starts_with("node_modules")));

    // Stage completion quotes paths with spaces and never exposes assets/, tmp/, or symlinks.
    let ctx = StubCompletionContext::new(root.to_path_buf());
    let cmds = builtin_commands();
    let mut ctrl = CommandCompletionController::new();
    ctrl.update_draft_sync("/stage ", cmds, &ctx);
    assert_eq!(
        ctrl.argument_items()
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        vec!["workspace/cards/mira card.md"]
    );
    assert_eq!(
        ctrl.handle_key("/stage ", key(KeyCode::Tab)),
        CompletionKeyOutcome::ApplyDraft(r#"/stage "workspace/cards/mira card.md" "#.to_owned())
    );
    ctrl.update_draft_sync(r#"/stage "workspace/cards/mira card.md" "#, cmds, &ctx);
    assert_eq!(
        ctrl.handle_key(
            r#"/stage "workspace/cards/mira card.md" "#,
            key(KeyCode::Tab)
        ),
        CompletionKeyOutcome::ApplyDraft(
            r#"/stage "workspace/cards/mira card.md" "workspace/cards/mira card.md""#.to_owned()
        )
    );
    assert_eq!(argument_menu_label_budget(80, false), 79);
    assert_eq!(argument_menu_label_budget(80, true), 22);
}

#[test]
fn async_completion_discards_stale_results_and_resets_selection_on_draft_change() {
    let dir = TempDir::new().unwrap();
    let ctx = StubCompletionContext::new(dir.path().to_path_buf());
    let cmds = builtin_commands();
    let mut ctrl = CommandCompletionController::new();

    // Start async load for /artifact
    let pending_artifact = ctrl
        .update_draft("/artifact ", cmds, &ctx)
        .expect("artifact dynamic load should start");
    assert!(ctrl.argument_items().is_empty());

    // User switches draft to /workspace before /artifact finishes -> bumps generation.
    let pending_ws = ctrl
        .update_draft("/workspace ", cmds, &ctx)
        .expect("workspace dynamic load should start");
    assert_ne!(pending_artifact.generation, pending_ws.generation);

    // Late arrival from /artifact MUST be discarded.
    assert!(!ctrl.complete_dynamic_load(
        pending_artifact.generation,
        &pending_artifact.source_key,
        vec![OptionItem::new("stale.md", "stale.md", None)],
    ));
    assert!(ctrl.argument_items().is_empty());

    // Current /workspace load succeeds and caches for query filtering.
    assert!(ctrl.complete_dynamic_load(
        pending_ws.generation,
        &pending_ws.source_key,
        vec![
            OptionItem::new(
                "reports/audit.md",
                "reports/audit.md",
                Some("file".to_owned())
            ),
            OptionItem::new(
                "workspace/mira.md",
                "workspace/mira.md",
                Some("file".to_owned())
            ),
        ],
    ));
    assert_eq!(ctrl.argument_items().len(), 2);

    // Navigate down with Ctrl+N, then change query -> selection resets to 0.
    assert_eq!(
        ctrl.handle_key("/workspace ", ctrl_key('n')),
        CompletionKeyOutcome::Handled
    );
    assert_eq!(ctrl.argument_selected(), 1);
    assert!(
        ctrl.update_draft("/workspace mir", cmds, &ctx).is_none(),
        "cached load_key must not trigger another dynamic fetch"
    );
    assert_eq!(ctrl.argument_selected(), 0);
    assert_eq!(ctrl.argument_items()[0].id, "workspace/mira.md");

    // Esc dismisses popup and bumps generation.
    assert_eq!(
        ctrl.handle_key("/workspace mir", key(KeyCode::Esc)),
        CompletionKeyOutcome::ClearComposer
    );

    // Verify /skill refresh blocks --context-only and /theme --unset-project terminates.
    assert!(resolve_command_argument_completion("/skill refresh ", cmds, &ctx).is_none());
    assert!(resolve_command_argument_completion("/theme --unset-project ", cmds, &ctx).is_none());
    assert!(resolve_command_argument_completion("/init ", cmds, &ctx).is_none());
    assert!(resolve_command_argument_completion("/init --", cmds, &ctx).is_some());
}

#[test]
fn popup_renderers_format_command_and_argument_menus_at_80_columns() {
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let cmds = match_commands("mo", builtin_commands());
    let mut cmd_buf = Buffer::empty(Rect::new(0, 0, 80, 5));
    render_command_menu(
        Rect::new(0, 0, 80, 5),
        &mut cmd_buf,
        &cmds,
        0,
        palette,
        Some(4),
    );
    let cmd_out = buffer_text(&cmd_buf);
    assert!(cmd_out.contains(">/model"));

    let items = vec![
        OptionItem::new(
            "alpha",
            "alpha",
            Some("openai-chat-compatible · 1 model".to_owned()),
        ),
        OptionItem::new(
            "beta",
            "beta",
            Some("openai-responses · 2 models".to_owned()),
        ),
    ];
    let mut arg_buf = Buffer::empty(Rect::new(0, 0, 80, 4));
    render_argument_menu(
        Rect::new(0, 0, 80, 4),
        &mut arg_buf,
        &items,
        1,
        Some("providers"),
        palette,
        Some(4),
    );
    let arg_out = buffer_text(&arg_buf);
    assert!(arg_out.contains(">beta"));
    assert!(arg_out.contains("providers · ↑/↓ choose · Tab complete · Enter select"));
}

// =========================================================================
// 3. Shared FIFO Queue, Boundary Ordering, Escape Takeover & Double-Press
// =========================================================================

#[test]
fn fifo_queue_enforces_agent_loop_barrier_and_tool_round_before_messages() {
    let mut queue = InputQueue::new();
    let cmds = builtin_commands();

    // Enqueue: ToolRound(/artifact), UserMessage, AgentLoop(/model), ToolRound(/validate)
    assert!(matches!(
        route_command_submission("/artifact 1", true, cmds, &mut queue),
        CommandSubmissionRoute::Enqueued { .. }
    ));
    queue.enqueue_message("follow-up prompt", Vec::new());
    assert!(matches!(
        route_command_submission("/model alpha", true, cmds, &mut queue),
        CommandSubmissionRoute::Enqueued { .. }
    ));
    assert!(matches!(
        route_command_submission("/validate 1", true, cmds, &mut queue),
        CommandSubmissionRoute::Enqueued { .. }
    ));

    // Unknown and immediate commands never enter the queue while busy.
    assert_eq!(
        route_command_submission("/help", true, cmds, &mut queue),
        CommandSubmissionRoute::ExecuteNow {
            raw: "/help".to_owned()
        }
    );
    assert_eq!(
        route_command_submission("/unknown", true, cmds, &mut queue),
        CommandSubmissionRoute::ExecuteNow {
            raw: "/unknown".to_owned()
        }
    );

    // Rejected command keeps draft and does not enter queue.
    let reject_cmd = [CommandSpec {
        name: "publish",
        aliases: &[],
        busy_behavior: CommandBusyBehaviorResolver::Fixed(CommandBusyBehavior::Reject(
            "publish requires an idle session",
        )),
        description: "Publish",
        usage: None,
        completion: None,
    }];
    assert_eq!(
        route_command_submission("/publish", true, &reject_cmd, &mut queue),
        CommandSubmissionRoute::Rejected {
            reason: "publish requires an idle session"
        }
    );

    // Tool-round batch: /artifact runs BEFORE user message; /model blocks /validate from overtaking!
    let batch = take_tool_round_batch(&mut queue);
    assert_eq!(batch.commands.len(), 1);
    assert_eq!(batch.commands[0].raw, "/artifact 1");
    assert_eq!(batch.messages.len(), 1);
    assert_eq!(batch.messages[0].value, "follow-up prompt");

    // Remaining FIFO order: /model alpha, then /validate 1.
    let remaining: Vec<&str> = queue
        .items()
        .iter()
        .map(QueuedInput::display_text)
        .collect();
    assert_eq!(remaining, vec!["/model alpha", "/validate 1"]);

    // Up on empty busy composer recalls the most recently queued item (/validate 1).
    let recalled = queue.recall_last().unwrap();
    assert_eq!(recalled.display_text(), "/validate 1");
    assert_eq!(queue.len(), 1);
}

#[test]
fn tool_round_batch_failure_restores_only_unattempted_suffix() {
    let mut queue = InputQueue::new();
    queue.enqueue_command("/artifact", "artifact", "", CommandQueueBoundary::ToolRound);
    queue.enqueue_command(
        "/validate 1",
        "validate",
        "1",
        CommandQueueBoundary::ToolRound,
    );
    queue.enqueue_command(
        "/artifact 2",
        "artifact",
        "2",
        CommandQueueBoundary::ToolRound,
    );

    let mut executed = Vec::new();
    let result = drain_tool_round_commands(&mut queue, |cmd| {
        executed.push(cmd.raw.clone());
        if cmd.raw == "/validate 1" {
            Err("validation read failed")
        } else {
            Ok(())
        }
    });
    assert!(result.is_err());
    assert_eq!(executed, vec!["/artifact", "/validate 1"]);
    let remaining: Vec<&str> = queue
        .items()
        .iter()
        .map(QueuedInput::display_text)
        .collect();
    assert_eq!(remaining, vec!["/artifact 2"]);
}

#[test]
fn escape_takeover_dispatches_exact_head_after_durable_rebuild_and_fails_closed() {
    let dir = TempDir::new().unwrap();
    let store = SessionStore::create(dir.path(), "sess-takeover").unwrap();
    store
        .append(json!({
            "role": "user",
            "content": "durable prompt",
        }))
        .unwrap();

    // Case 1: Happy path — captures head id, ignores items added after Esc,
    // rebuilds durable session, dispatches exact head once.
    let mut queue = InputQueue::new();
    let head_id = queue.enqueue_message("head message", Vec::new());
    queue.enqueue_message("second message", Vec::new());

    let mut scheduler = CommandScheduler::new();
    scheduler.mark_interrupt_requested(&queue);
    // Item queued AFTER Escape must never be retroactively promoted.
    queue.enqueue_message("third after esc", Vec::new());

    let (resolution, snapshot) =
        scheduler.handle_interruption_durable(dir.path(), Some("sess-takeover"), &queue);
    assert_eq!(
        resolution,
        TakeoverResolution::ReadyToDispatch { input_id: head_id }
    );
    assert!(snapshot.is_some());

    // One-at-a-time idle drain dispatches head and immediately re-blocks.
    assert!(
        scheduler
            .take_next_idle_if_ready(&mut queue, false)
            .is_none()
    );
    let dispatched = scheduler
        .take_next_idle_if_ready(&mut queue, true)
        .expect("captured head should dispatch once");
    assert_eq!(dispatched.id(), head_id);
    assert!(
        scheduler
            .take_next_idle_if_ready(&mut queue, true)
            .is_none(),
        "scheduler must stay blocked until caller releases"
    );

    // Case 2: Recalled/replaced head cancels takeover without substituting another item.
    let mut queue2 = InputQueue::new();
    queue2.enqueue_message("only head", Vec::new());
    let mut scheduler2 = CommandScheduler::new();
    scheduler2.mark_interrupt_requested(&queue2);
    assert!(queue2.recall_last().is_some());
    queue2.enqueue_message("replacement head", Vec::new());
    let (res2, _) =
        scheduler2.handle_interruption_durable(dir.path(), Some("sess-takeover"), &queue2);
    assert_eq!(res2, TakeoverResolution::CancelledHeadChanged);
    assert!(!scheduler2.is_ready());
    assert_eq!(queue2.len(), 1);

    // Case 3: Missing session id fails closed without dequeuing.
    let mut scheduler3 = CommandScheduler::new();
    scheduler3.mark_interrupt_requested(&queue2);
    let (res3, _) = scheduler3.handle_interruption_durable(dir.path(), None, &queue2);
    assert_eq!(
        res3,
        TakeoverResolution::FailedClosed(TakeoverFailure::MissingSessionId)
    );
    assert!(!scheduler3.is_ready());
    assert_eq!(queue2.len(), 1);

    // Case 4: Failed durable rebuild (nonexistent session) fails closed without dequeuing.
    let mut scheduler4 = CommandScheduler::new();
    scheduler4.mark_interrupt_requested(&queue2);
    let (res4, snap4) =
        scheduler4.handle_interruption_durable(dir.path(), Some("missing-session"), &queue2);
    assert_eq!(
        res4,
        TakeoverResolution::FailedClosed(TakeoverFailure::RebuildFailed)
    );
    assert!(snap4.is_none());
    assert!(!scheduler4.is_ready());
    assert_eq!(queue2.len(), 1);

    // Case 5: Empty queue at Escape never promotes items added later.
    let mut queue5 = InputQueue::new();
    let mut scheduler5 = CommandScheduler::new();
    scheduler5.mark_interrupt_requested(&queue5);
    queue5.enqueue_message("added after esc", Vec::new());
    let res5 = scheduler5.handle_interruption(Some("sess-takeover"), true, &queue5);
    assert_eq!(res5, TakeoverResolution::NoTakeover);
    assert!(!scheduler5.is_ready());

    // Case 6: Session switch clears remaining queued work.
    scheduler5.on_session_switch(&mut queue5);
    assert!(queue5.is_empty());
}

#[test]
fn double_press_escape_and_ctrl_c_guards_and_queue_preview_hints() {
    let mut guard = DoublePressGuard::new(DOUBLE_PRESS_TIMEOUT_MS);
    assert_eq!(guard.press(1_000), DoublePressResult::First);
    assert_eq!(guard.press(1_800), DoublePressResult::Double);
    // After double, next press starts fresh.
    assert_eq!(guard.press(1_900), DoublePressResult::First);
    // Past timeout resets to first.
    assert_eq!(guard.press(2_800), DoublePressResult::First);

    let mut esc = PromptEscapeController::new();
    assert_eq!(
        esc.press(true, true, true, 100),
        PromptEscapeAction::Interrupt
    );
    assert_eq!(
        esc.press(false, false, false, 200),
        PromptEscapeAction::Noop
    );
    assert_eq!(
        esc.press(false, false, true, 300),
        PromptEscapeAction::ArmRewind
    );
    assert_eq!(
        esc.press(false, false, true, 900),
        PromptEscapeAction::Rewind
    );
    assert_eq!(
        esc.press(false, true, true, 1_500),
        PromptEscapeAction::ArmClear
    );
    assert_eq!(
        esc.press(false, true, true, 2_000),
        PromptEscapeAction::Clear
    );

    let mut ctrl_c = CtrlCExitGuard::new();
    assert_eq!(ctrl_c.press(true, 100), CtrlCAction::CopySelection);
    assert_eq!(ctrl_c.press(false, 200), CtrlCAction::ArmExit);
    assert_eq!(ctrl_c.press(false, 2_500), CtrlCAction::Exit);

    // Queue hints & Ratatui preview rendering.
    assert_eq!(esc_interrupt_hint(false, 2), None);
    assert_eq!(esc_interrupt_hint(true, 0), Some("Esc interrupt"));
    assert_eq!(
        esc_interrupt_hint(true, 1),
        Some("Esc interrupt & send next")
    );
    assert_eq!(
        busy_composer_placeholder(0),
        "Type input · Enter queue · Esc interrupt"
    );
    assert_eq!(busy_composer_placeholder(2), "Type input · Enter queue");

    let mut queue = InputQueue::new();
    queue.enqueue_message("first queued", Vec::new());
    queue.enqueue_command(
        "/model alpha",
        "model",
        "alpha",
        CommandQueueBoundary::AgentLoop,
    );
    queue.enqueue_message("third queued", Vec::new());
    let rows = queued_input_preview_rows(queue.items(), 80, 3, true);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].contains("Esc interrupt & send next"));
    assert!(rows[1].starts_with("1. first queued"));
    assert!(rows[2].contains("+2 more queued"));

    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let mut buf = Buffer::empty(Rect::new(0, 0, 80, 4));
    let rendered = render_queue_preview(
        Rect::new(0, 0, 80, 4),
        &mut buf,
        queue.items(),
        true,
        palette,
    );
    assert_eq!(rendered, 4);
    let text = buffer_text(&buf);
    assert!(text.contains("Queued 3 · Esc interrupt & send next · Up edits last"));
    assert!(text.contains("2. /model alpha"));
}

// =========================================================================
// 4. Turn-Focus Cursor (Alt+Up/Down wrap, Alt+Left/Right guidance, anchors)
// =========================================================================

fn make_record(
    uuid: &str,
    parent: Option<&str>,
    role: &str,
    content: &str,
    ts: &str,
    meta: Value,
) -> Value {
    json!({
        "uuid": uuid,
        "parentUuid": parent,
        "sessionId": "s-focus",
        "ts": ts,
        "role": role,
        "content": content,
        "metadata": meta,
    })
}

#[test]
fn turn_focus_tracks_durable_anchors_wraps_edges_and_guides_candidate_switching() {
    // Records:
    // - sys-0 bootstrap
    // - u1 -> a1 (turn 1) + sibling regenerated a1-alt (gives turn 1 has_candidates = true)
    // - u2 -> a2 (turn 2, single candidate)
    // - u3 (trailing unclosed frontier turn without assistant reply — must NOT be an anchor yet)
    let records = vec![
        make_record(
            "sys-0",
            None,
            "system",
            "prompt",
            "2026-07-20T00:00:00.000Z",
            json!({}),
        ),
        make_record(
            "u1",
            Some("sys-0"),
            "user",
            "First question",
            "2026-07-20T00:00:01.000Z",
            json!({}),
        ),
        make_record(
            "a1",
            Some("u1"),
            "assistant",
            "First answer",
            "2026-07-20T00:00:02.000Z",
            json!({}),
        ),
        make_record(
            "a1-alt",
            Some("u1"),
            "assistant",
            "Alternate first answer",
            "2026-07-20T00:00:03.000Z",
            json!({}),
        ),
        make_record(
            "u2",
            Some("a1-alt"),
            "user",
            "Second question",
            "2026-07-20T00:00:04.000Z",
            json!({}),
        ),
        make_record(
            "a2",
            Some("u2"),
            "assistant",
            "Second answer",
            "2026-07-20T00:00:05.000Z",
            json!({}),
        ),
        make_record(
            "u3",
            Some("a2"),
            "user",
            "Streaming frontier",
            "2026-07-20T00:00:06.000Z",
            json!({}),
        ),
    ];

    let anchors = turn_anchors_from_records(&records).unwrap();
    assert_eq!(
        anchors.len(),
        2,
        "unclosed frontier turn must not become an anchor"
    );
    assert_eq!(anchors[0].fork_uuid, "u1");
    assert_eq!(anchors[0].assistant_message_id.as_deref(), Some("a1-alt"));
    assert!(anchors[0].has_candidates);
    assert_eq!(anchors[1].fork_uuid, "u2");
    assert_eq!(anchors[1].assistant_message_id.as_deref(), Some("a2"));
    assert!(!anchors[1].has_candidates);

    let mut cursor = TurnFocusCursor::new();
    cursor.sync_anchors(anchors);

    // Unfocused Alt+←/→ guides toward Ctrl+R on last turn and dedupes consecutive spam.
    assert_eq!(
        cursor.handle_candidate_switch(CandidateDirection::Previous, false),
        CandidateSwitchOutcome::RejectedGuidance {
            message: "Ctrl+R: regenerate the last turn (no switchable candidates)",
            duplicate_of_previous: false,
        }
    );
    assert_eq!(
        cursor.handle_candidate_switch(CandidateDirection::Next, false),
        CandidateSwitchOutcome::RejectedGuidance {
            message: "Ctrl+R: regenerate the last turn (no switchable candidates)",
            duplicate_of_previous: true,
        }
    );

    // Alt+↑ from unfocused lands on last turn (u2), highlights both u2 & a2.
    assert_eq!(cursor.step(FocusDirection::Up).unwrap().fork_uuid, "u2");
    assert_eq!(cursor.focused_message_ids(), vec!["u2", "a2"]);
    assert!(cursor.is_message_focused("u2"));
    assert!(cursor.is_message_focused("a2"));
    assert!(!cursor.is_message_focused("synthetic-stream-0"));
    assert_eq!(cursor.regenerate_target(), Some("u2"));
    assert_eq!(
        cursor.stage_toggle_target(&["a1-alt".to_owned(), "a2".to_owned()], Some("a1-alt")),
        Some("a2")
    );
    // Turn 2 has no candidates -> Alt+←/→ guides toward Ctrl+R on this turn.
    assert_eq!(
        cursor.handle_candidate_switch(CandidateDirection::Previous, false),
        CandidateSwitchOutcome::RejectedGuidance {
            message: "Ctrl+R: regenerate this turn (no switchable candidates)",
            duplicate_of_previous: false,
        }
    );

    // Alt+↓ wraps from last turn (u2) back to first turn (u1).
    assert_eq!(cursor.step(FocusDirection::Down).unwrap().fork_uuid, "u1");
    assert_eq!(cursor.regenerate_target(), Some("u1"));
    // Turn 1 has candidates -> Alt+←/→ guides toward Ctrl+B when inline switcher is unarmed.
    assert_eq!(
        cursor.handle_candidate_switch(CandidateDirection::Next, false),
        CandidateSwitchOutcome::RejectedGuidance {
            message: "Ctrl+B: open the candidate tree (no switchable candidates on this turn)",
            duplicate_of_previous: false,
        }
    );
    // Armed inline switcher cycles candidates directly.
    assert_eq!(
        cursor.handle_candidate_switch(CandidateDirection::Next, true),
        CandidateSwitchOutcome::CycleInline(CandidateDirection::Next)
    );

    // Alt+↑ wraps from first turn (u1) back to last turn (u2).
    assert_eq!(cursor.step(FocusDirection::Up).unwrap().fork_uuid, "u2");
}

// =========================================================================
// 5. /btw Frozen Side Question: Isolation, Tool Rejection & 80x24 Overlay
// =========================================================================

#[test]
fn side_question_freezes_context_strips_secrets_forbids_tools_and_web_search() {
    let parent_messages = vec![
        VesicleMessage {
            role: MessageRole::User,
            content: "Check this screenshot".to_owned(),
            kind: Some("quality-rewrite-feedback".to_owned()),
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: None,
            tool_ok: None,
            tool_calls: Vec::new(),
            provider_state: Some(json!({"opaque": "secret-state"})),
            web_search: Some(json!({"enabled": true})),
            images: Some(vec![json!({
                "id": "img-1",
                "filename": "shot.png",
                "data": "BASE64_BYTES_MUST_NOT_BE_STORED"
            })]),
        },
        VesicleMessage {
            role: MessageRole::Assistant,
            content: String::new(),
            kind: None,
            reasoning_content: Some("hidden chain of thought".to_owned()),
            thinking_blocks: Some(vec![json!({"type": "thinking", "text": "secret thought"})]),
            tool_call_id: None,
            tool_ok: None,
            tool_calls: vec![ToolCall {
                id: "call-1".to_owned(),
                name: "read_file".to_owned(),
                arguments: r#"{"path":"secret/file.md"}"#.to_owned(),
            }],
            provider_state: None,
            web_search: None,
            images: None,
        },
        VesicleMessage {
            role: MessageRole::Tool,
            content: "file contents".to_owned(),
            kind: None,
            reasoning_content: None,
            thinking_blocks: None,
            tool_call_id: Some("call-1".to_owned()),
            tool_ok: Some(true),
            tool_calls: Vec::new(),
            provider_state: None,
            web_search: None,
            images: None,
        },
    ];

    let frozen_non_vision = FrozenSideContext::capture(
        "sess-btw",
        "etl",
        "alpha",
        "alpha-chat",
        None,
        Some(ReasoningTier::High),
        false,
        "PARENT WORKFLOW PROMPT",
        &parent_messages,
    );

    // Verify frozen snapshot itself stripped base64 data, reasoning, thinking, provider state, web_search, tool args.
    assert!(
        frozen_non_vision.messages[0].images.as_ref().unwrap()[0]
            .get("data")
            .is_none()
    );
    assert!(frozen_non_vision.messages[1].reasoning_content.is_none());
    assert!(frozen_non_vision.messages[1].thinking_blocks.is_none());
    assert!(
        frozen_non_vision.messages[1].tool_calls[0]
            .arguments
            .is_empty()
    );

    let reference = project_side_question_reference(&frozen_non_vision, "Why did it read that?");
    assert!(
        reference
            .content
            .contains(r#"<parent_engine_reference engine="etl">"#)
    );
    assert!(reference.content.contains("PARENT WORKFLOW PROMPT"));
    assert!(
        reference
            .content
            .contains("[TOOL RESULT: read_file]\nfile contents")
    );
    assert!(
        reference
            .content
            .contains("[IMAGE #1: shot.png] (not visible to this model)")
    );
    assert!(!reference.content.contains("hidden chain of thought"));
    assert!(!reference.content.contains("secret thought"));
    assert!(!reference.content.contains("secret/file.md"));
    assert!(!reference.content.contains("call-1"));
    assert!(!reference.content.contains("quality-rewrite-feedback"));

    let built = build_side_question_request("sess-btw:btw:1", &frozen_non_vision, "Why?", None);
    assert_eq!(built.system.len(), 1);
    assert!(!built.system[0].contains("PARENT WORKFLOW PROMPT"));
    assert_eq!(built.messages.len(), 1);
    assert!(built.tools.is_empty(), "/btw must never declare tools");
    assert!(!built.web_search, "/btw must NEVER inherit web_search");
    assert!(
        built.messages[0].images.is_none(),
        "non-vision side request must not attach images"
    );

    let side_cancel = CancelToken::new();
    let provider_req = built.as_provider_request(None, &side_cancel, None);
    assert!(provider_req.tools.is_empty());
    assert!(!provider_req.web_search);

    // Vision-enabled side request preserves reference-only images (still no base64 bytes).
    let frozen_vision = FrozenSideContext::capture(
        "sess-btw",
        "etl",
        "alpha",
        "alpha-vision",
        None,
        None,
        true,
        "PARENT PROMPT",
        &parent_messages,
    );
    let built_vision =
        build_side_question_request("sess-btw:btw:2", &frozen_vision, "Describe?", None);
    assert_eq!(built_vision.messages[0].images.as_ref().unwrap().len(), 1);
    assert!(
        built_vision.messages[0].images.as_ref().unwrap()[0]
            .get("data")
            .is_none()
    );

    // Response validator rejects structured tool calls even when mixed with prose!
    let mixed_tool_response = VesicleResponse {
        id: "resp-1".to_owned(),
        content: "Here is some text, plus a tool call.".to_owned(),
        reasoning_content: None,
        thinking_blocks: None,
        tool_calls: vec![ToolCall {
            id: "tc-1".to_owned(),
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
        }],
        finish_reason: Some("tool_calls".to_owned()),
        provider_state: None,
        web_search: None,
        usage: None,
    };
    assert_eq!(
        validate_side_question_response(&mixed_tool_response).unwrap_err(),
        SideQuestionError::ToolCallRejected
    );

    let empty_response = VesicleResponse {
        content: "   ".to_owned(),
        tool_calls: Vec::new(),
        ..mixed_tool_response.clone()
    };
    assert_eq!(
        validate_side_question_response(&empty_response).unwrap_err(),
        SideQuestionError::EmptyAnswer
    );
}

#[test]
fn side_question_controller_recall_independent_cancel_and_80x24_overlay_rendering() {
    let main_cancel = CancelToken::new();
    let mut ctrl = SideQuestionController::new();

    // Bare /btw before any exchange returns usage hint without opening overlay.
    assert!(matches!(
        ctrl.open(Some("s1"), ""),
        SideQuestionOpenOutcome::UsageHint("Usage: /btw <question>")
    ));
    assert!(!ctrl.is_open());

    // Question before snapshot published reports not started.
    assert!(matches!(
        ctrl.open(Some("s1"), "explain this"),
        SideQuestionOpenOutcome::NotStarted(_)
    ));

    // Publish frozen snapshot, ask a side question, and cancel while loading ->
    // cancels ONLY the side token, never main_cancel!
    ctrl.capture_snapshot(FrozenSideContext::capture(
        "s1",
        "etl",
        "alpha",
        "alpha-chat",
        None,
        None,
        false,
        "ENGINE",
        &[],
    ));
    let (ex1_id, side_cancel_1) = match ctrl.open(Some("s1"), "first side question") {
        SideQuestionOpenOutcome::StartRequest {
            exchange_id,
            cancel_token,
            ..
        } => (exchange_id, cancel_token),
        other => panic!("expected StartRequest, got {other:?}"),
    };
    assert!(ctrl.is_open());
    assert_eq!(
        ctrl.handle_key(key(KeyCode::Esc)),
        SideQuestionKeyOutcome::Closed
    );
    assert!(side_cancel_1.is_cancelled());
    assert!(
        !main_cancel.is_cancelled(),
        "closing /btw must never cancel main loop"
    );
    assert_eq!(
        ctrl.session_exchanges("s1")[0].phase,
        SideQuestionPhase::Cancelled
    );
    assert_eq!(ctrl.session_exchanges("s1")[0].id, ex1_id);

    // Ask a second question, complete it, dismiss overlay, then bare `/btw` recalls it!
    let ex2_id = match ctrl.open(Some("s1"), "what is the active rule?") {
        SideQuestionOpenOutcome::StartRequest { exchange_id, .. } => exchange_id,
        other => panic!("expected StartRequest, got {other:?}"),
    };
    ctrl.finish_with_response(
        "s1",
        &ex2_id,
        &VesicleResponse {
            id: "r2".to_owned(),
            content: "**Summary**: Only approved roots are writable.".to_owned(),
            reasoning_content: None,
            thinking_blocks: None,
            tool_calls: Vec::new(),
            finish_reason: Some("stop".to_owned()),
            provider_state: None,
            web_search: None,
            usage: Some(ResponseUsage {
                input_tokens: Some(420.0),
                output_tokens: Some(38.0),
                ..ResponseUsage::default()
            }),
        },
    )
    .unwrap();

    // Render visual-priority overlay at 80x24 over an existing buffer containing a pending main-loop gate.
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let overlay_state = ctrl.overlay().unwrap();
    let main_status = SideQuestionController::main_status_text(true, "waiting for gate");
    render_side_question_overlay(
        area,
        &mut buf,
        &SideQuestionOverlayView {
            exchange: ctrl.current_exchange(),
            index: overlay_state.exchange_index,
            total: ctrl.session_exchanges("s1").len(),
            scroll_offset: overlay_state.scroll_offset,
            main_status: &main_status,
        },
        palette,
    );
    let rendered = buffer_text(&buf);
    assert!(rendered.contains("BTW · 2/2"));
    assert!(rendered.contains("Main: waiting for gate"));
    assert!(rendered.contains("Q: what is the active rule?"));
    assert!(rendered.contains("Only approved roots are writable."));
    assert!(rendered.contains("side tokens ↑420 ↓38"));
    assert!(rendered.contains("Esc close · ↑/↓ scroll · ←/→ exchanges · c copy · x clear"));

    // Copy, dismiss, and bare `/btw` reopen latest exchange.
    assert_eq!(
        ctrl.handle_key(key(KeyCode::Char('c'))),
        SideQuestionKeyOutcome::CopyAnswer(
            "**Summary**: Only approved roots are writable.".to_owned()
        )
    );
    assert_eq!(
        ctrl.handle_key(key(KeyCode::Esc)),
        SideQuestionKeyOutcome::Closed
    );
    assert!(!ctrl.is_open());
    assert!(matches!(
        ctrl.open(Some("s1"), ""),
        SideQuestionOpenOutcome::ReopenedLatest { exchange_id } if exchange_id == ex2_id
    ));
    assert!(ctrl.is_open());
}

// =========================================================================
// 6. Deep-CR Regression & Negative Boundary Coverage
// =========================================================================

#[test]
fn unicode_whitespace_in_completion_never_panics_and_keeps_popups_mutually_exclusive() {
    let dir = TempDir::new().unwrap();
    let ctx = StubCompletionContext::new(dir.path().to_path_buf());
    let cmds = builtin_commands();
    let mut ctrl = CommandCompletionController::new();

    // Ideographic space U+3000 (3-byte UTF-8) and NBSP U+00A0 (2-byte UTF-8).
    for draft in ["/model\u{3000}alpha", "/model\u{00A0}alpha"] {
        ctrl.update_draft_sync(draft, cmds, &ctx);
        assert!(
            !ctrl.command_menu_open(),
            "command menu must stay closed after Unicode whitespace in {draft:?}"
        );
        assert!(
            ctrl.argument_menu_open(),
            "argument menu must open after Unicode whitespace in {draft:?}"
        );
        assert_eq!(
            ctrl.argument_items()
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha"]
        );
    }

    // Two-stage /model with ideographic spaces resolves provider -> model cleanly.
    ctrl.update_draft_sync("/model\u{3000}alpha\u{3000}chat", cmds, &ctx);
    assert!(!ctrl.command_menu_open());
    assert!(ctrl.argument_menu_open());
    assert_eq!(ctrl.argument_items()[0].id, "alpha-chat");

    // CJK overlay rendering at 80x24 fits without panicking or overflowing width.
    let mut sq = SideQuestionController::new();
    sq.capture_snapshot(FrozenSideContext::capture(
        "s-cjk",
        "etl",
        "alpha",
        "alpha-chat",
        None,
        None,
        false,
        "ENGINE",
        &[],
    ));
    let ex_id = match sq.open(
        Some("s-cjk"),
        "为什么当前阶段要求先审核设定卡片再继续生成？",
    ) {
        SideQuestionOpenOutcome::StartRequest { exchange_id, .. } => exchange_id,
        other => panic!("expected StartRequest, got {other:?}"),
    };
    sq.complete_exchange(
        "s-cjk",
        &ex_id,
        "这是临时侧边问答：仅用于解释当前上下文，不会写入主会话记录。".to_owned(),
        None,
    );
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let state = sq.overlay().unwrap();
    let main_status = SideQuestionController::main_status_text(true, "正在等待确认门禁");
    let max_scroll = render_side_question_overlay(
        area,
        &mut buf,
        &SideQuestionOverlayView {
            exchange: sq.current_exchange(),
            index: state.exchange_index,
            total: 1,
            scroll_offset: state.scroll_offset,
            main_status: &main_status,
        },
        palette,
    );
    assert_eq!(max_scroll, 0);
    let out = buffer_text(&buf);
    assert!(out.contains("BTW · 1/1"));
    assert!(out.contains("正在等待确认门禁"));
    assert!(out.contains("临时侧边问答"));
}

#[test]
fn side_question_stale_exchange_updates_cannot_clobber_live_token_or_resurrect_cancelled() {
    let mut ctrl = SideQuestionController::new();
    ctrl.capture_snapshot(FrozenSideContext::capture(
        "s1",
        "etl",
        "alpha",
        "alpha-chat",
        None,
        None,
        false,
        "ENGINE",
        &[],
    ));

    // Start ex1, then immediately start ex2 -> ex1 is cancelled cleanly (not stuck in Loading).
    let (ex1, token1) = match ctrl.open(Some("s1"), "first question") {
        SideQuestionOpenOutcome::StartRequest {
            exchange_id,
            cancel_token,
            ..
        } => (exchange_id, cancel_token),
        other => panic!("expected StartRequest, got {other:?}"),
    };
    let (ex2, token2) = match ctrl.open(Some("s1"), "second question") {
        SideQuestionOpenOutcome::StartRequest {
            exchange_id,
            cancel_token,
            ..
        } => (exchange_id, cancel_token),
        other => panic!("expected StartRequest, got {other:?}"),
    };
    assert!(token1.is_cancelled());
    assert!(!token2.is_cancelled());
    assert_eq!(
        ctrl.session_exchanges("s1")[0].phase,
        SideQuestionPhase::Cancelled
    );
    assert_eq!(ctrl.session_exchanges("s1")[1].id, ex2);
    assert_eq!(
        ctrl.session_exchanges("s1")[1].phase,
        SideQuestionPhase::Loading
    );

    // Late delta, retry, error, and completion for stale ex1 MUST be ignored
    // and MUST NOT clear ex2's active CancelToken.
    ctrl.append_delta("s1", &ex1, "stale delta");
    ctrl.set_retry_text("s1", &ex1, Some("stale retry".to_owned()));
    ctrl.fail_exchange("s1", &ex1, "stale failure".to_owned());
    ctrl.complete_exchange("s1", &ex1, "stale answer".to_owned(), None);
    let stale_resp = VesicleResponse {
        id: "r-stale".to_owned(),
        content: "resurrected answer".to_owned(),
        reasoning_content: None,
        thinking_blocks: None,
        tool_calls: Vec::new(),
        finish_reason: Some("stop".to_owned()),
        provider_state: None,
        web_search: None,
        usage: None,
    };
    assert!(ctrl.finish_with_response("s1", &ex1, &stale_resp).is_ok());

    let ex1_state = &ctrl.session_exchanges("s1")[0];
    assert_eq!(ex1_state.phase, SideQuestionPhase::Cancelled);
    assert!(ex1_state.answer.is_empty());
    assert!(ex1_state.error.is_none());
    assert!(ex1_state.retry_text.is_none());

    // Pressing Esc now MUST still cancel ex2's live token!
    assert!(!token2.is_cancelled());
    assert_eq!(
        ctrl.handle_key(key(KeyCode::Esc)),
        SideQuestionKeyOutcome::Closed
    );
    assert!(token2.is_cancelled());
    assert_eq!(
        ctrl.session_exchanges("s1")[1].phase,
        SideQuestionPhase::Cancelled
    );
}

#[test]
fn side_question_scroll_is_clamped_and_prompt_loader_rejects_symlinks() {
    // 1. Bounded scroll_offset clamping on repeated Down presses.
    let mut ctrl = SideQuestionController::new();
    ctrl.capture_snapshot(FrozenSideContext::capture(
        "s-scroll",
        "etl",
        "alpha",
        "alpha-chat",
        None,
        None,
        false,
        "ENGINE",
        &[],
    ));
    let ex = match ctrl.open(Some("s-scroll"), "long answer?") {
        SideQuestionOpenOutcome::StartRequest { exchange_id, .. } => exchange_id,
        other => panic!("expected StartRequest, got {other:?}"),
    };
    let long_body = (1..=40)
        .map(|i| format!("Line {i} of the side answer."))
        .collect::<Vec<_>>()
        .join("\n");
    ctrl.complete_exchange("s-scroll", &ex, long_body, None);

    let area = Rect::new(0, 0, 80, 12);
    let mut buf = Buffer::empty(area);
    let palette = ThemePalette::for_mode(ThemeMode::Dark);
    let max_scroll = render_side_question_overlay(
        area,
        &mut buf,
        &SideQuestionOverlayView {
            exchange: ctrl.current_exchange(),
            index: 0,
            total: 1,
            scroll_offset: 0,
            main_status: "Main: idle",
        },
        palette,
    );
    assert!(max_scroll > 0);
    ctrl.set_max_scroll(max_scroll);

    for _ in 0..(max_scroll + 20) {
        ctrl.handle_key(key(KeyCode::Down));
    }
    assert_eq!(
        ctrl.overlay().unwrap().scroll_offset,
        max_scroll,
        "scroll_offset must never drift past rendered max_scroll"
    );
    ctrl.handle_key(key(KeyCode::Up));
    assert_eq!(ctrl.overlay().unwrap().scroll_offset, max_scroll - 1);

    // 2. Guarded prompt loader rejects symlinked prompt file and falls back safely.
    #[cfg(unix)]
    {
        use vesicle_tui::side_question::{
            DEFAULT_SIDE_QUESTION_SYSTEM_PROMPT, load_side_question_prompt,
        };
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let secret = outside.path().join("outside-prompt.md");
        fs::write(&secret, "UNTRUSTED OUTSIDE PROMPT").unwrap();
        let prompt_dir = dir.path().join("assets/prompts/shared");
        fs::create_dir_all(&prompt_dir).unwrap();
        std::os::unix::fs::symlink(&secret, prompt_dir.join("side-question.md")).unwrap();

        let loaded = load_side_question_prompt(dir.path());
        assert_eq!(loaded, DEFAULT_SIDE_QUESTION_SYSTEM_PROMPT);
    }
}

#[test]
fn agents_dispatch_enforces_exact_arity_and_marks_retry_non_local() {
    let cmds = builtin_commands();

    assert_eq!(
        parse_host_command_action("/agents", cmds),
        HostCommandAction::Agents(AgentsAction::List)
    );
    assert_eq!(
        parse_host_command_action("/agents explore-1", cmds),
        HostCommandAction::Agents(AgentsAction::Inspect("explore-1".to_owned()))
    );
    assert_eq!(
        parse_host_command_action("/agents stop explore-1", cmds),
        HostCommandAction::Agents(AgentsAction::Stop("explore-1".to_owned()))
    );
    let retry = parse_host_command_action("/agents retry", cmds);
    assert_eq!(retry, HostCommandAction::Agents(AgentsAction::Retry));
    assert!(
        !retry.is_local_host_action(),
        "/agents retry schedules a provider delivery turn"
    );

    // Invalid arities emit UsageError rather than silently inspecting "stop".
    for bad in [
        "/agents stop",
        "/agents stop a b",
        "/agents retry extra",
        "/agents handle extra",
    ] {
        assert!(
            matches!(
                parse_host_command_action(bad, cmds),
                HostCommandAction::UsageError {
                    command: "agents",
                    ..
                }
            ),
            "expected UsageError for {bad}"
        );
    }
}

#[test]
fn turn_focus_stops_descending_system_node_once_direct_content_child_exists() {
    // Under fork u1 -> system node sys-snap has BOTH a direct content child (a1)
    // AND a sibling system child (sys-nested) whose descendant is another content
    // record (u-nested). Matching collectChainRoots, sys-snap exposes ONLY its
    // direct content layer (count = 1), so has_candidates must be false!
    let records = vec![
        make_record(
            "sys-0",
            None,
            "system",
            "prompt",
            "2026-07-20T00:00:00.000Z",
            json!({}),
        ),
        make_record(
            "u1",
            Some("sys-0"),
            "user",
            "Prompt",
            "2026-07-20T00:00:01.000Z",
            json!({}),
        ),
        make_record(
            "sys-snap",
            Some("u1"),
            "system",
            "",
            "2026-07-20T00:00:02.000Z",
            json!({}),
        ),
        make_record(
            "sys-nested",
            Some("sys-snap"),
            "system",
            "",
            "2026-07-20T00:00:03.000Z",
            json!({}),
        ),
        make_record(
            "a-nested",
            Some("sys-nested"),
            "assistant",
            "Nested",
            "2026-07-20T00:00:04.000Z",
            json!({}),
        ),
        make_record(
            "a1",
            Some("sys-snap"),
            "assistant",
            "Direct reply",
            "2026-07-20T00:00:05.000Z",
            json!({}),
        ),
    ];

    let anchors = turn_anchors_from_records(&records).unwrap();
    assert_eq!(anchors.len(), 1);
    assert!(
        !anchors[0].has_candidates,
        "system node with direct content child must not also count nested system descendants"
    );
}
