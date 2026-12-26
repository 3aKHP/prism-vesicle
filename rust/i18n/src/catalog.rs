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
