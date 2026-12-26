use crate::Locale;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Template {
    Simple(&'static str),
    Plural {
        one: &'static str,
        other: &'static str,
    },
}

macro_rules! define_catalog {
    (
        $(
            $variant:ident => $id:literal {
                en: $en:expr,
                zh_cn: $zh:expr,
            }
        ),* $(,)?
    ) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum MessageKey {
            $( $variant, )*
        }

        pub const ALL_MESSAGE_KEYS: &[MessageKey] = &[
            $( MessageKey::$variant, )*
        ];

        impl MessageKey {
            pub const fn as_str(self) -> &'static str {
                match self {
                    $( Self::$variant => $id, )*
                }
            }
        }

        pub(crate) const fn template_for(locale: Locale, key: MessageKey) -> Template {
            match (locale, key) {
                $( (Locale::En, MessageKey::$variant) => $en, )*
                $( (Locale::ZhCn, MessageKey::$variant) => $zh, )*
            }
        }
    };
}

use Template::{Plural, Simple};

define_catalog! {
    // common.*
    CommonConfirm => "common.confirm" {
        en: Simple("Confirm"),
        zh_cn: Simple("确认"),
    },
    CommonCancel => "common.cancel" {
        en: Simple("Cancel"),
        zh_cn: Simple("取消"),
    },
    CommonYes => "common.yes" {
        en: Simple("Yes"),
        zh_cn: Simple("是"),
    },
    CommonNo => "common.no" {
        en: Simple("No"),
        zh_cn: Simple("否"),
    },
    CommonClose => "common.close" {
        en: Simple("Close"),
        zh_cn: Simple("关闭"),
    },
    CommonBack => "common.back" {
        en: Simple("Back"),
        zh_cn: Simple("返回"),
    },
    CommonNotConfigured => "common.not_configured" {
        en: Simple("not configured"),
        zh_cn: Simple("未配置"),
    },

    // tui.*
    TuiStatusIdle => "tui.status.idle" {
        en: Simple("Idle"),
        zh_cn: Simple("空闲"),
    },
    TuiStatusWorking => "tui.status.working" {
        en: Simple("Working"),
        zh_cn: Simple("处理中"),
    },
    TuiStatusInputRequired => "tui.status.input_required" {
        en: Simple("Input required"),
        zh_cn: Simple("等待输入"),
    },
    TuiFoldedLines => "tui.reading.folded_lines" {
        en: Plural {
            one: "{count} line folded",
            other: "{count} lines folded",
        },
        zh_cn: Plural {
            one: "已折叠 {count} 行",
            other: "已折叠 {count} 行",
        },
    },
    TuiHiddenLines => "tui.reading.hidden_lines" {
        en: Plural {
            one: "{count} hidden line",
            other: "{count} hidden lines",
        },
        zh_cn: Plural {
            one: "已隐藏 {count} 行",
            other: "已隐藏 {count} 行",
        },
    },
    TuiMoreLines => "tui.reading.more_lines" {
        en: Plural {
            one: "{count} more line",
            other: "{count} more lines",
        },
        zh_cn: Plural {
            one: "还有 {count} 行",
            other: "还有 {count} 行",
        },
    },
    TuiScrollPosition => "tui.reading.scroll_position" {
        en: Simple("lines {start}-{end} of {total}"),
        zh_cn: Simple("第 {start}-{end} 行 / 共 {total} 行"),
    },
    TuiTabToRead => "tui.reading.tab_to_read" {
        en: Simple("Tab to read"),
        zh_cn: Simple("按 Tab 阅读"),
    },
    TuiThemeHeader => "tui.theme.header" {
        en: Simple("Theme"),
        zh_cn: Simple("主题"),
    },
    TuiThemePreference => "tui.theme.preference" {
        en: Simple("preference: {value}"),
        zh_cn: Simple("偏好: {value}"),
    },
    TuiThemeSource => "tui.theme.source" {
        en: Simple("source: {value}"),
        zh_cn: Simple("来源: {value}"),
    },
    TuiThemeResolved => "tui.theme.resolved" {
        en: Simple("resolved: {value}"),
        zh_cn: Simple("当前生效: {value}"),
    },
    TuiThemeDefaultHint => "tui.theme.default_hint" {
        en: Simple("default follows the terminal's own light/dark mode (dark until a terminal reports)."),
        zh_cn: Simple("default 跟随终端自身的浅色/深色模式（终端上报前默认深色）。"),
    },
    TuiThemeAutoHint => "tui.theme.auto_hint" {
        en: Simple("auto follows the clock: light 07:00–19:00 local, dark otherwise. Next boundary: {boundary}."),
        zh_cn: Simple("auto 跟随本地时间：07:00–19:00 浅色，其余时段深色。下次切换：{boundary}。"),
    },
    TuiLanguageSwitched => "tui.language.switched" {
        en: Simple("Interface language switched to {language}."),
        zh_cn: Simple("界面语言已切换为 {language}。"),
    },
    TuiPendingDecisionStrip => "tui.decision.pending_strip" {
        en: Simple("Pending {kind} decision on Chat (Ctrl+O to answer)"),
        zh_cn: Simple("对话页有待处理的 {kind} 决策（按 Ctrl+O 前往处理）"),
    },
    TuiEmptyHeroHint => "tui.hero.entry_hint" {
        en: Simple("Type a message to begin, or enter /help for local commands."),
        zh_cn: Simple("输入消息开始对话，或输入 /help 查看本地命令。"),
    },
    TuiInterruptBusy => "tui.composer.interrupt" {
        en: Simple("Esc interrupt"),
        zh_cn: Simple("Esc 中断"),
    },
    TuiInterruptAndSendNext => "tui.composer.interrupt_and_send_next" {
        en: Simple("Esc interrupt & send next"),
        zh_cn: Simple("Esc 中断并发送下一条"),
    },
    TuiComposerPlaceholder => "tui.composer.placeholder" {
        en: Simple("Type a message or /command..."),
        zh_cn: Simple("输入消息或 /命令..."),
    },
    TuiComposerPendingNotice => "tui.composer.pending_notice" {
        en: Simple("A pending {kind} decision requires your answer on Chat (press Ctrl+O)."),
        zh_cn: Simple("对话页有待处理的 {kind} 决策，请按 Ctrl+O 前往处理。"),
    },
    TuiCtrlCExitHint => "tui.exit.ctrl_c_hint" {
        en: Simple("Press Ctrl+C again within 3s to exit."),
        zh_cn: Simple("3 秒内再次按 Ctrl+C 退出。"),
    },
    TuiEscClearHint => "tui.composer.esc_clear_hint" {
        en: Simple("Press Esc again to clear the draft."),
        zh_cn: Simple("再次按 Esc 清空当前草稿。"),
    },
    TuiEscRewindHint => "tui.composer.esc_rewind_hint" {
        en: Simple("Press Esc again to open /rewind."),
        zh_cn: Simple("再次按 Esc 打开 /rewind。"),
    },
    TuiNoProvidersConfigured => "tui.provider.not_configured" {
        en: Simple("No provider configured yet. Run `vesicle-rust-dev setup` or configure providers.yaml."),
        zh_cn: Simple("尚未配置模型服务商。请运行 `vesicle-rust-dev setup` 或编辑 providers.yaml。"),
    },
    TuiSessionStarted => "tui.session.started" {
        en: Simple("Started new session ({engine})."),
        zh_cn: Simple("已创建新会话（{engine}）。"),
    },
    TuiSessionResumed => "tui.session.resumed" {
        en: Simple("Resumed session {session_id}."),
        zh_cn: Simple("已恢复会话 {session_id}。"),
    },
    TuiModelSwitched => "tui.model.switched" {
        en: Simple("Switched model to {provider}/{model}."),
        zh_cn: Simple("已切换模型至 {provider}/{model}。"),
    },
    TuiEngineSwitched => "tui.engine.switched" {
        en: Simple("Switched engine to {engine}."),
        zh_cn: Simple("已切换引擎至 {engine}。"),
    },
    TuiPermissionModeSet => "tui.permissions.set" {
        en: Simple("Permission mode set to {mode}."),
        zh_cn: Simple("权限模式已设为 {mode}。"),
    },
    TuiWebSearchToggled => "tui.websearch.toggled" {
        en: Simple("Built-in web search: {state}."),
        zh_cn: Simple("内置联网搜索：{state}。"),
    },
    TuiEffortSet => "tui.effort.set" {
        en: Simple("Reasoning effort set to {tier}."),
        zh_cn: Simple("推理强度已设为 {tier}。"),
    },
    TuiReasoningSet => "tui.reasoning.set" {
        en: Simple("Reasoning display set to {mode}."),
        zh_cn: Simple("推理展示模式已设为 {mode}。"),
    },
    TuiCompactComplete => "tui.compact.complete" {
        en: Simple("Session compacted successfully."),
        zh_cn: Simple("会话上下文压缩完成。"),
    },
    TuiRewindComplete => "tui.rewind.complete" {
        en: Simple("Rewind completed ({mode})."),
        zh_cn: Simple("回退完成（{mode}）。"),
    },
    TuiBranchSwitched => "tui.branch.switched" {
        en: Simple("Switched active branch to {leaf}."),
        zh_cn: Simple("已切换当前分支至 {leaf}。"),
    },
    TuiTitleUpdated => "tui.title.updated" {
        en: Simple("Session title updated: {title}"),
        zh_cn: Simple("会话标题已更新：{title}"),
    },
    TuiSkillActivated => "tui.skill.activated" {
        en: Simple("Activated skill {name}."),
        zh_cn: Simple("已激活技能 {name}。"),
    },
    TuiStageBootstrapped => "tui.stage.bootstrapped" {
        en: Simple("Stage session initialized ({session_id})."),
        zh_cn: Simple("Stage 会话已初始化（{session_id}）。"),
    },
    TuiMigrationComplete => "tui.migration.complete" {
        en: Simple("Session migration completed for {session_id}."),
        zh_cn: Simple("会话 {session_id} 迁移完成。"),
    },
    TuiMessagesPanelTitle => "tui.messages.title" {
        en: Simple(" Messages "),
        zh_cn: Simple(" 消息 "),
    },
    TuiCommandQueued => "tui.queue.command_queued" {
        en: Simple("Queued command ({count}): {command}"),
        zh_cn: Simple("命令已入队（{count}）：{command}"),
    },
    TuiEffortStatus => "tui.effort.status" {
        en: Simple("Reasoning effort: {tier}"),
        zh_cn: Simple("当前推理强度：{tier}"),
    },
    TuiReasoningStatus => "tui.reasoning.status" {
        en: Simple("Reasoning display: {mode}"),
        zh_cn: Simple("当前推理展示：{mode}"),
    },
    TuiStageRequiresCommand => "tui.stage.requires_command" {
        en: Simple("Stage sessions require `/stage <character-card-path> <scenario-card-path>`."),
        zh_cn: Simple("Stage 会话请使用 `/stage <character-card-path> <scenario-card-path>` 启动。"),
    },
    TuiWorkspaceError => "tui.workspace.error" {
        en: Simple("Workspace error: {detail}"),
        zh_cn: Simple("工作区错误：{detail}"),
    },
    TuiNoArtifactsFound => "tui.artifacts.none" {
        en: Simple("No artifacts found."),
        zh_cn: Simple("未找到产物文件。"),
    },
    TuiPermissionStatus => "tui.permissions.status" {
        en: Simple("Permission mode: {mode}"),
        zh_cn: Simple("当前权限模式：{mode}"),
    },
    TuiThemeSessionSet => "tui.theme.session_set" {
        en: Simple("Theme set to {value} (session)."),
        zh_cn: Simple("当前会话主题已设为 {value}。"),
    },
    CliInteractiveTtyRequired => "cli.tty_required" {
        en: Simple("Interactive terminal (TTY) is required on both stdin and stdout."),
        zh_cn: Simple("此命令需要交互式终端（stdin 与 stdout 均须为 TTY）。"),
    },

    // setup.*
    SetupTitle => "setup.title" {
        en: Simple("Prism Vesicle Setup"),
        zh_cn: Simple("Prism Vesicle 引导配置"),
    },
    SetupWelcome => "setup.welcome" {
        en: Simple("Configure your provider, model, and workspace preferences."),
        zh_cn: Simple("配置模型服务商、默认模型与工作区偏好。"),
    },
    SetupStepProgress => "setup.step_progress" {
        en: Simple("Step {current} of {total}"),
        zh_cn: Simple("第 {current} / {total} 步"),
    },
    SetupLanguagePrompt => "setup.language_prompt" {
        en: Simple("Select interface language"),
        zh_cn: Simple("选择界面语言"),
    },
    SetupProviderPrompt => "setup.provider_prompt" {
        en: Simple("Select or add a provider profile"),
        zh_cn: Simple("选择或添加服务商配置"),
    },
    SetupComplete => "setup.complete" {
        en: Simple("Setup complete. You can now launch Prism Vesicle."),
        zh_cn: Simple("配置完成，现在可以启动 Prism Vesicle。"),
    },

    // cli.*
    CliHelp => "cli.help" {
        en: Simple("vesicle-rust-dev — Rust development entry\n\nUsage: vesicle-rust-dev [--lang en|zh-CN] [--help | --version]\n       vesicle-rust-dev tui [PROJECT] [--engine ID] [--provider ID] [--model ID] [--resume SESSION_ID] [--dark | --light] [--lang en|zh-CN] [--dangerously-skip-permissions]\n       vesicle-rust-dev setup [--lang en|zh-CN] [--dark | --light]\n       vesicle-rust-dev config path\n       vesicle-rust-dev config show <providers|env|permissions|mcp|quality|settings|preferences>\n       vesicle-rust-dev config validate\n       vesicle-rust-dev config discover-models PROVIDER\n       vesicle-rust-dev doctor\n       vesicle-rust-dev debug markdown-runtime\n       vesicle-rust-dev prompt dump|shape --engine ID\n       vesicle-rust-dev instructions read|update|resolve|init [--help]\n       vesicle-rust-dev artifact list|preview|validate [--help]\n       vesicle-rust-dev validate --validators LIST [--file FILE | --text TEXT]\n       vesicle-rust-dev quality check|benchmark|recover|settle [--help]\n       vesicle-rust-dev stage bootstrap|inspect|list-cards [--help]\n       vesicle-rust-dev config set FILE KEY VALUE | unset FILE KEY\n       vesicle-rust-dev config add-provider --json ENTRY | remove-provider ID\n       vesicle-rust-dev config add-model PROVIDER --json ENTRY | remove-model PROVIDER ID\n       vesicle-rust-dev config add-mcp --json ENTRY | remove-mcp ID\n       vesicle-rust-dev config env-set-empty KEY | env-set-proxy URL | env-remove KEY\n       vesicle-rust-dev assets verify-inventory DIRECTORY [--bundled]\n       vesicle-rust-dev assets verify DIRECTORY | install DIRECTORY | use ID@VERSION\n       vesicle-rust-dev assets status | rollback | init [--global]\n       vesicle-rust-dev assets materialize assets/PATH [--global]\n       vesicle-rust-dev skills --help\n       vesicle-rust-dev loop --help\n       vesicle-rust-dev provider --help\n       vesicle-rust-dev mcp --help\n       vesicle-rust-dev process --help\n       vesicle-rust-dev agents --help\n       vesicle-rust-dev tool schemas\n       vesicle-rust-dev tool exec PROJECT TOOL_NAME --json ARGS [--session SESSION_ID --message-id UUID]\n       vesicle-rust-dev inspect-session FILE [--head UUID]\n       vesicle-rust-dev verify-attachments PROJECT FILE [--head UUID]\n\n       vesicle-rust-dev restore-candidate SOURCE FIXTURE_COPY HEAD [--stage-only]\n\n       vesicle-rust-dev session --help\n       vesicle-rust-dev session list PROJECT [--include-subagents]\n       vesicle-rust-dev session snapshot PROJECT SESSION_ID [--head UUID] [--synthesize-dangling] [--materialize-images]\n       vesicle-rust-dev session candidate-tree PROJECT SESSION_ID\n       vesicle-rust-dev session rewind-points PROJECT SESSION_ID [--head UUID]\n       vesicle-rust-dev session rewind PROJECT SESSION_ID MESSAGE_ID --mode <conversation|code|both> [--head UUID]\n       vesicle-rust-dev session candidate-preview|candidate-switch PROJECT SESSION_ID TARGET_LEAF\n       vesicle-rust-dev session fork-baseline PROJECT SESSION_ID FORK_POINT_UUID\n       vesicle-rust-dev session init-checkpoint|taint-checkpoint PROJECT SESSION_ID MESSAGE_ID\n       vesicle-rust-dev session append PROJECT SESSION_ID --json RECORD [--parent UUID | --expected-head UUID]\n       vesicle-rust-dev session migrate-preflight PROJECT SESSION_ID\n       vesicle-rust-dev session migrate PROJECT SESSION_ID [--confirm] [--expected-head UUID] [--fault-after-archive]\n       vesicle-rust-dev session migrate-rollback PROJECT SESSION_ID ARCHIVE_PATH [--protect-path REL_PATH]...\n\nSession inspection is read-only. Restore applies to a separate candidate fixture copy.\nBy default, the scripted loop uses offline provider and shell fixtures.\nUse the existing vesicle command for supported workflows.\n"),
        zh_cn: Simple("vesicle-rust-dev — Rust 开发入口\n\n用法: vesicle-rust-dev [--lang en|zh-CN] [--help | --version]\n       vesicle-rust-dev tui [PROJECT] [--engine ID] [--provider ID] [--model ID] [--resume SESSION_ID] [--dark | --light] [--lang en|zh-CN] [--dangerously-skip-permissions]\n       vesicle-rust-dev setup [--lang en|zh-CN] [--dark | --light]\n       vesicle-rust-dev config path\n       vesicle-rust-dev config show <providers|env|permissions|mcp|quality|settings|preferences>\n       vesicle-rust-dev config validate\n       vesicle-rust-dev config discover-models PROVIDER\n       vesicle-rust-dev doctor\n       vesicle-rust-dev debug markdown-runtime\n       vesicle-rust-dev prompt dump|shape --engine ID\n       vesicle-rust-dev instructions read|update|resolve|init [--help]\n       vesicle-rust-dev artifact list|preview|validate [--help]\n       vesicle-rust-dev validate --validators LIST [--file FILE | --text TEXT]\n       vesicle-rust-dev quality check|benchmark|recover|settle [--help]\n       vesicle-rust-dev stage bootstrap|inspect|list-cards [--help]\n       vesicle-rust-dev config set FILE KEY VALUE | unset FILE KEY\n       vesicle-rust-dev config add-provider --json ENTRY | remove-provider ID\n       vesicle-rust-dev config add-model PROVIDER --json ENTRY | remove-model PROVIDER ID\n       vesicle-rust-dev config add-mcp --json ENTRY | remove-mcp ID\n       vesicle-rust-dev config env-set-empty KEY | env-set-proxy URL | env-remove KEY\n       vesicle-rust-dev assets verify-inventory DIRECTORY [--bundled]\n       vesicle-rust-dev assets verify DIRECTORY | install DIRECTORY | use ID@VERSION\n       vesicle-rust-dev assets status | rollback | init [--global]\n       vesicle-rust-dev assets materialize assets/PATH [--global]\n       vesicle-rust-dev skills --help\n       vesicle-rust-dev loop --help\n       vesicle-rust-dev provider --help\n       vesicle-rust-dev mcp --help\n       vesicle-rust-dev process --help\n       vesicle-rust-dev agents --help\n       vesicle-rust-dev tool schemas\n       vesicle-rust-dev tool exec PROJECT TOOL_NAME --json ARGS [--session SESSION_ID --message-id UUID]\n       vesicle-rust-dev inspect-session FILE [--head UUID]\n       vesicle-rust-dev verify-attachments PROJECT FILE [--head UUID]\n\n       vesicle-rust-dev restore-candidate SOURCE FIXTURE_COPY HEAD [--stage-only]\n\n       vesicle-rust-dev session --help\n       vesicle-rust-dev session list PROJECT [--include-subagents]\n       vesicle-rust-dev session snapshot PROJECT SESSION_ID [--head UUID] [--synthesize-dangling] [--materialize-images]\n       vesicle-rust-dev session candidate-tree PROJECT SESSION_ID\n       vesicle-rust-dev session rewind-points PROJECT SESSION_ID [--head UUID]\n       vesicle-rust-dev session rewind PROJECT SESSION_ID MESSAGE_ID --mode <conversation|code|both> [--head UUID]\n       vesicle-rust-dev session candidate-preview|candidate-switch PROJECT SESSION_ID TARGET_LEAF\n       vesicle-rust-dev session fork-baseline PROJECT SESSION_ID FORK_POINT_UUID\n       vesicle-rust-dev session init-checkpoint|taint-checkpoint PROJECT SESSION_ID MESSAGE_ID\n       vesicle-rust-dev session append PROJECT SESSION_ID --json RECORD [--parent UUID | --expected-head UUID]\n       vesicle-rust-dev session migrate-preflight PROJECT SESSION_ID\n       vesicle-rust-dev session migrate PROJECT SESSION_ID [--confirm] [--expected-head UUID] [--fault-after-archive]\n       vesicle-rust-dev session migrate-rollback PROJECT SESSION_ID ARCHIVE_PATH [--protect-path REL_PATH]...\n\n会话检查为只读操作，恢复操作仅作用于独立的候选夹具副本。\n默认情况下，scripted loop 使用离线服务商与 Shell 夹具。\n支持的工作流请使用现有的 vesicle 命令。\n"),
    },
    CliTuiHelp => "cli.tui_help" {
        en: Simple("Usage: vesicle-rust-dev tui [PROJECT] [--engine ID] [--provider ID] [--model ID] [--resume SESSION_ID] [--dark | --light] [--lang en|zh-CN] [--dangerously-skip-permissions]\n\nLaunch the interactive Prism Vesicle terminal UI backed by the Rust HostRuntime.\n"),
        zh_cn: Simple("用法: vesicle-rust-dev tui [PROJECT] [--engine ID] [--provider ID] [--model ID] [--resume SESSION_ID] [--dark | --light] [--lang en|zh-CN] [--dangerously-skip-permissions]\n\n启动由 Rust HostRuntime 驱动的 Prism Vesicle 交互式终端界面。\n"),
    },
    CliSetupHelp => "cli.setup_help" {
        en: Simple("Usage: vesicle-rust-dev setup [--lang en|zh-CN] [--dark | --light]\n\nLaunch the interactive Prism Vesicle guided onboarding wizard.\n"),
        zh_cn: Simple("用法: vesicle-rust-dev setup [--lang en|zh-CN] [--dark | --light]\n\n启动 Prism Vesicle 交互式引导配置向导。\n"),
    },
    CliUnsupportedArguments => "cli.unsupported_arguments" {
        en: Simple("Unsupported arguments. Use --help for available commands."),
        zh_cn: Simple("不支持的参数。请使用 --help 查看可用命令。"),
    },
    CliInvalidConfigUsage => "cli.invalid_config_usage" {
        en: Simple("Invalid config command or arguments. Use --help for configuration usage."),
        zh_cn: Simple("无效的配置命令或参数。请使用 --help 查看配置用法。"),
    },
    CliSessionInspectionReadOnly => "cli.session_inspection_read_only" {
        en: Simple("Session inspection is read-only."),
        zh_cn: Simple("会话检查为只读操作。"),
    },
    CliProductHelp => "cli.product_help" {
        en: Simple("Prism Vesicle — Agent Harness host and TUI for durable Prism Engine workflows\n\nUsage:\n  vesicle [project-directory]\n  vesicle [flags] [project-directory]\n  vesicle [flags] -- [project-directory]\n  vesicle <command> [args]\n\nFlags:\n  -v, -V, --version                print the Prism Vesicle version and exit\n  -h, --help                       print this usage and exit\n      --engine <id>                select initial Engine profile (default: etl)\n      --provider <id>              override default provider profile\n      --model <id>                 override default model\n  -r, --resume[=<session-id>]      open the session picker on startup (or resume <session-id>)\n      --dark                       launch TUI/Setup with the dark theme (process-scoped)\n      --light                      launch TUI/Setup with the light theme (process-scoped)\n      --lang <en|zh-CN>            select interface language for this process\n      --dangerously-skip-permissions  skip approval prompts for this process only\n\nCommands:\n  setup          launch the guided onboarding wizard\n  tui            launch the interactive terminal UI (alias: launch)\n  doctor         inspect configuration, providers, Harness assets, and skills [--json]\n  assets         manage Harness asset packs and sparse overrides (status, verify, install, use, rollback, init, materialize)\n  skills         list, inspect, validate, create, enable, disable, and install Agent Skills\n  prompt         inspect composed Engine prompts (dump, shape)\n  config         inspect and edit user-level configuration\n  instructions   manage persistent instructions\n  artifact       list, preview, and validate project artifacts\n  validate       run artifact validators\n  quality        run Output Quality Guard checks and benchmarks\n  stage          bootstrap and inspect Stage sessions\n  agents         inspect and run SubAgents\n  mcp            inspect MCP configuration and servers\n  session        inspect and maintain durable sessions\n  process        inspect managed background processes\n  debug          run runtime diagnostics (markdown-runtime, tui-bootstrap)\n"),
        zh_cn: Simple("Prism Vesicle — 面向持久 Prism Engine 工作流的 Agent Harness 宿主与终端界面\n\n用法:\n  vesicle [项目目录]\n  vesicle [选项] [项目目录]\n  vesicle [选项] -- [项目目录]\n  vesicle <命令> [参数]\n\n选项:\n  -v, -V, --version                输出 Prism Vesicle 版本号并退出\n  -h, --help                       输出此帮助信息并退出\n      --engine <id>                指定初始引擎配置（默认：etl）\n      --provider <id>              覆盖默认服务商配置\n      --model <id>                 覆盖默认模型\n  -r, --resume[=<session-id>]      启动时打开会话选择器（或直接恢复指定会话）\n      --dark                       以深色主题启动终端界面或引导配置（仅本次进程有效）\n      --light                      以浅色主题启动终端界面或引导配置（仅本次进程有效）\n      --lang <en|zh-CN>            指定本次进程的界面语言\n      --dangerously-skip-permissions  本次进程跳过权限审批提示\n\n命令:\n  setup          启动交互式引导配置向导\n  tui            启动交互式终端界面（别名：launch）\n  doctor         检查配置、服务商、Harness 资产与技能状态 [--json]\n  assets         管理 Harness 资产包与稀疏覆盖层（status、verify、install、use、rollback、init、materialize）\n  skills         列出、检查、校验、创建、启用、禁用及安装 Agent Skills\n  prompt         检查组合后的引擎提示词（dump、shape）\n  config         查看与编辑用户级配置\n  instructions   管理持久指令\n  artifact       列出、预览并校验项目产物\n  validate       运行产物校验器\n  quality        运行输出质量守卫检查与基准测试\n  stage          初始化与检查 Stage 会话\n  agents         检查与运行子代理\n  mcp            检查 MCP 配置与服务\n  session        检查与维护持久会话\n  process        检查受管后台进程\n  debug          运行运行时自检（markdown-runtime、tui-bootstrap）\n"),
    },
    CliProductTuiHelp => "cli.product_tui_help" {
        en: Simple("Usage: vesicle tui [PROJECT] [--engine ID] [--provider ID] [--model ID] [-r | --resume[=SESSION_ID]] [--dark | --light] [--lang en|zh-CN] [--dangerously-skip-permissions]\n\nLaunch the interactive Prism Vesicle terminal UI.\n"),
        zh_cn: Simple("用法: vesicle tui [项目目录] [--engine ID] [--provider ID] [--model ID] [-r | --resume[=SESSION_ID]] [--dark | --light] [--lang en|zh-CN] [--dangerously-skip-permissions]\n\n启动 Prism Vesicle 交互式终端界面。\n"),
    },
    CliProductSetupHelp => "cli.product_setup_help" {
        en: Simple("Usage: vesicle setup [--lang en|zh-CN] [--dark | --light] [--dangerously-skip-permissions]\n\nLaunch the interactive Prism Vesicle guided onboarding wizard.\n"),
        zh_cn: Simple("用法: vesicle setup [--lang en|zh-CN] [--dark | --light] [--dangerously-skip-permissions]\n\n启动 Prism Vesicle 交互式引导配置向导。\n"),
    },

    // errors.*
    ErrorConfigInvalidLanguage => "errors.config.invalid_language" {
        en: Simple("Unsupported language '{value}'. Supported locales: en, zh-CN."),
        zh_cn: Simple("不支持的语言“{value}”。支持的语言：en、zh-CN。"),
    },
    ErrorConfigInvalidTheme => "errors.config.invalid_theme" {
        en: Simple("Invalid theme '{value}'. Expected dark, light, default, or auto."),
        zh_cn: Simple("无效的主题“{value}”。请使用 dark、light、default 或 auto。"),
    },
    ErrorConfigInvalidValue => "errors.config.invalid_value" {
        en: Simple("Invalid configuration value for {key}."),
        zh_cn: Simple("{key} 的配置值无效。"),
    },
    ErrorProviderUnavailable => "errors.provider.unavailable" {
        en: Simple("Provider '{provider}' is unavailable."),
        zh_cn: Simple("服务商“{provider}”当前不可用。"),
    },
    ErrorSessionNotFound => "errors.session.not_found" {
        en: Simple("Session '{session_id}' was not found."),
        zh_cn: Simple("未找到会话“{session_id}”。"),
    },
    ErrorUnexpected => "errors.unexpected" {
        en: Simple("Unexpected error: {detail}"),
        zh_cn: Simple("发生意外错误：{detail}"),
    },
}
