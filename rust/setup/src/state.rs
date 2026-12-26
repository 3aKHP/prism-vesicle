use std::{
    collections::BTreeSet,
    fmt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use url::Url;
use vesicle_i18n::{Locale, MessageKey, t_for};
use vesicle_permissions::PermissionMode;

use crate::config_writer::{SetupConfiguration, SetupWriteResult};

pub const ENGINE_IDS: [&str; 7] = [
    "etl",
    "runtime",
    "evaluate",
    "weaver",
    "weaver-orch",
    "dyad",
    "stage",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SetupStep {
    Welcome,
    ProviderProtocol,
    BaseUrl,
    ApiKey,
    Discovering,
    DiscoveryError,
    Models,
    AddModel,
    DefaultModel,
    TavilyChoice,
    TavilyKey,
    McpChoice,
    McpName,
    McpUrl,
    McpAuth,
    McpHeader,
    McpSecret,
    McpEngines,
    McpTesting,
    McpResult,
    McpMore,
    Permissions,
    ProjectChoice,
    Project,
    Review,
    Saving,
    Complete,
    SaveError,
}

pub const ALL_SETUP_STEPS: [SetupStep; 28] = [
    SetupStep::Welcome,
    SetupStep::ProviderProtocol,
    SetupStep::BaseUrl,
    SetupStep::ApiKey,
    SetupStep::Discovering,
    SetupStep::DiscoveryError,
    SetupStep::Models,
    SetupStep::AddModel,
    SetupStep::DefaultModel,
    SetupStep::TavilyChoice,
    SetupStep::TavilyKey,
    SetupStep::McpChoice,
    SetupStep::McpName,
    SetupStep::McpUrl,
    SetupStep::McpAuth,
    SetupStep::McpHeader,
    SetupStep::McpSecret,
    SetupStep::McpEngines,
    SetupStep::McpTesting,
    SetupStep::McpResult,
    SetupStep::McpMore,
    SetupStep::Permissions,
    SetupStep::ProjectChoice,
    SetupStep::Project,
    SetupStep::Review,
    SetupStep::Saving,
    SetupStep::Complete,
    SetupStep::SaveError,
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SetupProviderPreset {
    #[default]
    ChatCompatible,
    OpenAiResponses,
    MimoResponses,
    DeepSeekResponses,
}

impl SetupProviderPreset {
    pub const ALL: [Self; 4] = [
        Self::ChatCompatible,
        Self::OpenAiResponses,
        Self::MimoResponses,
        Self::DeepSeekResponses,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompatible => "chat-compatible",
            Self::OpenAiResponses => "openai-responses",
            Self::MimoResponses => "mimo-responses",
            Self::DeepSeekResponses => "deepseek-responses",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::ChatCompatible => 0,
            Self::OpenAiResponses => 1,
            Self::MimoResponses => 2,
            Self::DeepSeekResponses => 3,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::OpenAiResponses,
            2 => Self::MimoResponses,
            3 => Self::DeepSeekResponses,
            _ => Self::ChatCompatible,
        }
    }

    pub const fn label(self, locale: Locale) -> &'static str {
        match (locale, self) {
            (Locale::En, Self::ChatCompatible) => "OpenAI-compatible Chat",
            (Locale::En, Self::OpenAiResponses) => "OpenAI Responses",
            (Locale::En, Self::MimoResponses) => "MiMo Responses subset",
            (Locale::En, Self::DeepSeekResponses) => "DeepSeek Responses subset",
            (Locale::ZhCn, Self::ChatCompatible) => "OpenAI 兼容 Chat",
            (Locale::ZhCn, Self::OpenAiResponses) => "OpenAI Responses",
            (Locale::ZhCn, Self::MimoResponses) => "MiMo Responses 子集",
            (Locale::ZhCn, Self::DeepSeekResponses) => "DeepSeek Responses 子集",
        }
    }

    pub const fn detail(self, locale: Locale) -> &'static str {
        match (locale, self) {
            (Locale::En, Self::ChatCompatible) => "Broadest third-party compatibility",
            (Locale::En, Self::OpenAiResponses) => "Official public profile over HTTP",
            (Locale::En, Self::MimoResponses) => "Pinned 2026-07-30 subset over HTTP",
            (Locale::En, Self::DeepSeekResponses) => "Pinned 2026-08-19 subset over HTTP",
            (Locale::ZhCn, Self::ChatCompatible) => "最广泛的第三方服务兼容性",
            (Locale::ZhCn, Self::OpenAiResponses) => "官方公开 HTTP 协议配置",
            (Locale::ZhCn, Self::MimoResponses) => "固定 2026-07-30 HTTP 子集",
            (Locale::ZhCn, Self::DeepSeekResponses) => "固定 2026-08-19 HTTP 子集",
        }
    }
}

/// First-run persistent permission choices. Intentionally excludes `YOLO`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum SetupPermissionChoice {
    #[default]
    Momentum,
    Inertia,
    Manual,
}

impl SetupPermissionChoice {
    pub const ALL: [Self; 3] = [Self::Momentum, Self::Inertia, Self::Manual];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Momentum => "MOMENTUM",
            Self::Inertia => "INERTIA",
            Self::Manual => "MANUAL",
        }
    }

    pub const fn index(self) -> usize {
        match self {
            Self::Momentum => 0,
            Self::Inertia => 1,
            Self::Manual => 2,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Inertia,
            2 => Self::Manual,
            _ => Self::Momentum,
        }
    }

    pub const fn to_permission_mode(self) -> PermissionMode {
        match self {
            Self::Momentum => PermissionMode::Momentum,
            Self::Inertia => PermissionMode::Inertia,
            Self::Manual => PermissionMode::Manual,
        }
    }

    pub const fn label(self, locale: Locale) -> &'static str {
        match (locale, self) {
            (Locale::En, Self::Momentum) => "Recommended",
            (Locale::En, Self::Inertia) => "More cautious",
            (Locale::En, Self::Manual) => "Ask every time",
            (Locale::ZhCn, Self::Momentum) => "推荐",
            (Locale::ZhCn, Self::Inertia) => "更谨慎",
            (Locale::ZhCn, Self::Manual) => "每次询问",
        }
    }

    pub const fn detail(self, locale: Locale) -> &'static str {
        match (locale, self) {
            (Locale::En, Self::Momentum) => {
                "Reads and ordinary workspace changes proceed; shell stays off"
            }
            (Locale::En, Self::Inertia) => "Reads proceed; changes ask first",
            (Locale::En, Self::Manual) => "Every model-visible tool asks first",
            (Locale::ZhCn, Self::Momentum) => "读取与常规工作区变更自动继续；shell 保持关闭",
            (Locale::ZhCn, Self::Inertia) => "读取自动继续；变更前先询问",
            (Locale::ZhCn, Self::Manual) => "每次调用模型可见工具前都先询问",
        }
    }
}

impl TryFrom<PermissionMode> for SetupPermissionChoice {
    type Error = &'static str;

    fn try_from(mode: PermissionMode) -> Result<Self, Self::Error> {
        match mode {
            PermissionMode::Momentum => Ok(Self::Momentum),
            PermissionMode::Inertia => Ok(Self::Inertia),
            PermissionMode::Manual => Ok(Self::Manual),
            PermissionMode::Yolo => Err("YOLO cannot be saved by Setup."),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SetupMcpAuth {
    #[default]
    None,
    Bearer,
    CustomHeader,
}

impl SetupMcpAuth {
    pub const fn index(self) -> usize {
        match self {
            Self::None => 0,
            Self::Bearer => 1,
            Self::CustomHeader => 2,
        }
    }

    pub const fn from_index(index: usize) -> Self {
        match index {
            1 => Self::Bearer,
            2 => Self::CustomHeader,
            _ => Self::None,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupMcpServer {
    pub name: String,
    pub url: String,
    pub auth: SetupMcpAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    pub enabled_engines: Vec<String>,
}

impl fmt::Debug for SetupMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupMcpServer")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("auth", &self.auth)
            .field("header_name", &self.header_name)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("enabled_engines", &self.enabled_engines)
            .finish()
    }
}

impl SetupMcpServer {
    pub fn empty_draft() -> Self {
        Self {
            name: String::new(),
            url: String::new(),
            auth: SetupMcpAuth::None,
            header_name: None,
            secret: None,
            enabled_engines: vec!["etl".into(), "evaluate".into()],
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct SetupInputState {
    pub value: String,
    /// Cursor position measured in Unicode scalar (`char`) count.
    pub cursor: usize,
}

impl fmt::Debug for SetupInputState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupInputState")
            .field("len_chars", &self.value.chars().count())
            .field("cursor", &self.cursor)
            .finish()
    }
}

impl SetupInputState {
    pub fn new(value: impl Into<String>) -> Self {
        let value = value.into();
        let cursor = value.chars().count();
        Self { value, cursor }
    }

    fn clamp_cursor(&mut self) {
        let total = self.value.chars().count();
        if self.cursor > total {
            self.cursor = total;
        }
    }

    pub fn byte_offset(&self) -> usize {
        self.value
            .char_indices()
            .nth(self.cursor)
            .map_or(self.value.len(), |(idx, _)| idx)
    }

    pub fn insert_char(&mut self, ch: char) {
        self.clamp_cursor();
        let idx = self.byte_offset();
        self.value.insert(idx, ch);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, text: &str) {
        self.clamp_cursor();
        let mut sanitized = String::with_capacity(text.len());
        let mut in_newline_run = false;
        for ch in text.chars() {
            if ch == '\r' || ch == '\n' {
                if !in_newline_run {
                    sanitized.push(' ');
                    in_newline_run = true;
                }
            } else {
                in_newline_run = false;
                sanitized.push(ch);
            }
        }
        let idx = self.byte_offset();
        self.value.insert_str(idx, &sanitized);
        self.cursor += sanitized.chars().count();
    }

    pub fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let prev = self.cursor - 1;
        let start = self
            .value
            .char_indices()
            .nth(prev)
            .map_or(0, |(idx, _)| idx);
        let end = self.byte_offset();
        self.value.replace_range(start..end, "");
        self.cursor = prev;
    }

    pub fn delete(&mut self) {
        self.clamp_cursor();
        let total = self.value.chars().count();
        if self.cursor >= total {
            return;
        }
        let start = self.byte_offset();
        let end = self
            .value
            .char_indices()
            .nth(self.cursor + 1)
            .map_or(self.value.len(), |(idx, _)| idx);
        self.value.replace_range(start..end, "");
    }

    pub fn move_left(&mut self) {
        self.clamp_cursor();
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        self.clamp_cursor();
        let total = self.value.chars().count();
        if self.cursor < total {
            self.cursor += 1;
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.value.chars().count();
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    pub fn delete_word_before_cursor(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let chars: Vec<char> = self.value.chars().collect();
        let mut target = self.cursor;
        while target > 0 && chars[target - 1].is_whitespace() {
            target -= 1;
        }
        while target > 0 && !chars[target - 1].is_whitespace() {
            target -= 1;
        }
        let start = self
            .value
            .char_indices()
            .nth(target)
            .map_or(0, |(idx, _)| idx);
        let end = self.byte_offset();
        self.value.replace_range(start..end, "");
        self.cursor = target;
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDiscoveryOutput {
    pub base_url: String,
    pub endpoint: String,
    pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTestOutput {
    pub tool_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub era: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProjectInputReturnStep {
    #[default]
    ProjectChoice,
    Review,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SetupState {
    pub step: SetupStep,
    pub selected_index: usize,
    pub input: SetupInputState,
    pub status: String,
    pub status_is_error: bool,
    pub provider_preset: SetupProviderPreset,
    pub base_url: String,
    pub api_key: String,
    pub models: Vec<String>,
    pub selected_models: Vec<String>,
    pub default_model: String,
    pub tavily_api_key: String,
    pub mcp_servers: Vec<SetupMcpServer>,
    pub mcp_draft: SetupMcpServer,
    pub mcp_test_result: Option<McpTestOutput>,
    pub mcp_test_error: String,
    pub permission_mode: SetupPermissionChoice,
    pub project_directory: String,
    pub project_input_return_step: ProjectInputReturnStep,
    pub write_result: Option<SetupWriteResult>,
}

impl SetupState {
    /// Lightweight empty state used only as a temporary swap target during
    /// state transitions without performing any environment lookups.
    pub(crate) fn placeholder() -> Self {
        Self {
            step: SetupStep::Welcome,
            selected_index: 0,
            input: SetupInputState::default(),
            status: String::new(),
            status_is_error: false,
            provider_preset: SetupProviderPreset::ChatCompatible,
            base_url: String::new(),
            api_key: String::new(),
            models: Vec::new(),
            selected_models: Vec::new(),
            default_model: String::new(),
            tavily_api_key: String::new(),
            mcp_servers: Vec::new(),
            mcp_draft: SetupMcpServer {
                name: String::new(),
                url: String::new(),
                auth: SetupMcpAuth::None,
                header_name: None,
                secret: None,
                enabled_engines: Vec::new(),
            },
            mcp_test_result: None,
            mcp_test_error: String::new(),
            permission_mode: SetupPermissionChoice::Momentum,
            project_directory: String::new(),
            project_input_return_step: ProjectInputReturnStep::ProjectChoice,
            write_result: None,
        }
    }
}

impl fmt::Debug for SetupState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetupState")
            .field("step", &self.step)
            .field("selected_index", &self.selected_index)
            .field("input", &self.input)
            .field("status", &self.status)
            .field("status_is_error", &self.status_is_error)
            .field("provider_preset", &self.provider_preset)
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                &(!self.api_key.is_empty()).then_some("<redacted>"),
            )
            .field("models", &self.models)
            .field("selected_models", &self.selected_models)
            .field("default_model", &self.default_model)
            .field(
                "tavily_api_key",
                &(!self.tavily_api_key.is_empty()).then_some("<redacted>"),
            )
            .field("mcp_servers", &self.mcp_servers)
            .field("mcp_draft", &self.mcp_draft)
            .field("mcp_test_result", &self.mcp_test_result)
            .field("mcp_test_error", &self.mcp_test_error)
            .field("permission_mode", &self.permission_mode)
            .field("project_directory", &self.project_directory)
            .field("project_input_return_step", &self.project_input_return_step)
            .field("write_result", &self.write_result)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum SetupEffect {
    DiscoverModels { base_url: String, api_key: String },
    TestMcp { server: SetupMcpServer },
    SaveConfiguration { configuration: SetupConfiguration },
}

impl fmt::Debug for SetupEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DiscoverModels { base_url, .. } => f
                .debug_struct("DiscoverModels")
                .field("base_url", base_url)
                .field("api_key", &"<redacted>")
                .finish(),
            Self::TestMcp { server } => f.debug_struct("TestMcp").field("server", server).finish(),
            Self::SaveConfiguration { configuration } => f
                .debug_struct("SaveConfiguration")
                .field("configuration", configuration)
                .finish(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupEffectResult {
    DiscoverySucceeded(ModelDiscoveryOutput),
    DiscoveryFailed(String),
    McpTestSucceeded(McpTestOutput),
    McpTestFailed(String),
    SaveSucceeded(SetupWriteResult),
    SaveFailed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupAction {
    SetInput(SetupInputState),
    MoveSelection(isize),
    Back,
    SubmitInput(String),
    Choose,
    ToggleMulti,
    AddModelInput,
    ContinueMulti,
    EffectResult(SetupEffectResult),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupCompletion {
    pub launch: bool,
    pub project_directory: Option<PathBuf>,
    pub write_result: Option<SetupWriteResult>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupTransition {
    pub state: SetupState,
    pub effect: Option<SetupEffect>,
    pub completion: Option<SetupCompletion>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetupChoiceItem {
    pub label: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupMultiSelectChoice<T> {
    Value(T),
    Back,
}

pub fn create_initial_setup_state(
    env: &dyn Fn(&str) -> Option<String>,
    initial_step: SetupStep,
    locale: Locale,
) -> SetupState {
    SetupState {
        step: initial_step,
        selected_index: 0,
        input: SetupInputState::default(),
        status: match locale {
            Locale::En => "Use arrow keys and Enter. Ctrl+Q exits Setup.".into(),
            Locale::ZhCn => "使用方向键与 Enter 操作，按 Ctrl+Q 退出引导配置。".into(),
        },
        status_is_error: false,
        provider_preset: SetupProviderPreset::ChatCompatible,
        base_url: String::new(),
        api_key: String::new(),
        models: Vec::new(),
        selected_models: Vec::new(),
        default_model: String::new(),
        tavily_api_key: String::new(),
        mcp_servers: Vec::new(),
        mcp_draft: SetupMcpServer::empty_draft(),
        mcp_test_result: None,
        mcp_test_error: String::new(),
        permission_mode: SetupPermissionChoice::Momentum,
        project_directory: default_project_directory(env)
            .to_string_lossy()
            .into_owned(),
        project_input_return_step: ProjectInputReturnStep::ProjectChoice,
        write_result: None,
    }
}

pub fn transition_setup(
    state: SetupState,
    action: SetupAction,
    env: &dyn Fn(&str) -> Option<String>,
    locale: Locale,
) -> SetupTransition {
    match action {
        SetupAction::SetInput(input) => unchanged(SetupState { input, ..state }),
        SetupAction::MoveSelection(delta) => {
            let count = setup_selection_count(&state, locale);
            let selected_index = wrap_index(state.selected_index, delta, count);
            unchanged(SetupState {
                selected_index,
                ..state
            })
        }
        SetupAction::Back => unchanged(go_back(state, locale)),
        SetupAction::SubmitInput(value) => submit_input(state, &value, env, locale),
        SetupAction::Choose => choose_current(state, env, locale),
        SetupAction::ToggleMulti => unchanged(toggle_multi_value(state)),
        SetupAction::AddModelInput => unchanged(if state.step == SetupStep::Models {
            enter_input(state, SetupStep::AddModel, "", None, locale)
        } else {
            state
        }),
        SetupAction::ContinueMulti => continue_multi_select(state, locale),
        SetupAction::EffectResult(result) => unchanged(apply_effect_result(state, result, locale)),
    }
}

pub const fn is_setup_input_step(step: SetupStep) -> bool {
    matches!(
        step,
        SetupStep::BaseUrl
            | SetupStep::ApiKey
            | SetupStep::AddModel
            | SetupStep::TavilyKey
            | SetupStep::McpName
            | SetupStep::McpUrl
            | SetupStep::McpHeader
            | SetupStep::McpSecret
            | SetupStep::Project
    )
}

pub const fn is_setup_secret_step(step: SetupStep) -> bool {
    matches!(
        step,
        SetupStep::ApiKey | SetupStep::TavilyKey | SetupStep::McpSecret
    )
}

pub const fn setup_is_busy(step: SetupStep) -> bool {
    matches!(
        step,
        SetupStep::Discovering | SetupStep::McpTesting | SetupStep::Saving
    )
}

pub const fn setup_choice_supports_back(step: SetupStep) -> bool {
    matches!(
        step,
        SetupStep::ProviderProtocol
            | SetupStep::DiscoveryError
            | SetupStep::DefaultModel
            | SetupStep::TavilyChoice
            | SetupStep::McpChoice
            | SetupStep::McpAuth
            | SetupStep::McpResult
            | SetupStep::McpMore
            | SetupStep::Permissions
            | SetupStep::ProjectChoice
            | SetupStep::Review
    )
}

pub fn setup_choice_items(state: &SetupState, locale: Locale) -> Vec<SetupChoiceItem> {
    let mut items = base_choice_items(state, locale);
    if setup_choice_supports_back(state.step) {
        items.push(SetupChoiceItem {
            label: t_for(locale, MessageKey::CommonBack, &[]),
            detail: Some(match locale {
                Locale::En => "Return to the previous step".into(),
                Locale::ZhCn => "返回上一步".into(),
            }),
        });
    }
    items
}

pub fn setup_selection_count(state: &SetupState, locale: Locale) -> usize {
    match state.step {
        SetupStep::Models => state.models.len() + 1,
        SetupStep::McpEngines => ENGINE_IDS.len() + 1,
        _ => setup_choice_items(state, locale).len(),
    }
}

pub fn setup_multi_select_choices<T: Clone>(values: &[T]) -> Vec<SetupMultiSelectChoice<T>> {
    let mut choices: Vec<SetupMultiSelectChoice<T>> = values
        .iter()
        .cloned()
        .map(SetupMultiSelectChoice::Value)
        .collect();
    choices.push(SetupMultiSelectChoice::Back);
    choices
}

pub fn setup_multi_select_value_at<T>(
    choices: &[SetupMultiSelectChoice<T>],
    index: usize,
) -> Option<&T> {
    match choices.get(index) {
        Some(SetupMultiSelectChoice::Value(value)) => Some(value),
        _ => None,
    }
}

pub fn setup_multi_select_back_at<T>(choices: &[SetupMultiSelectChoice<T>], index: usize) -> bool {
    matches!(choices.get(index), Some(SetupMultiSelectChoice::Back))
}

pub fn setup_review_back_index(project_directory: &str) -> usize {
    usize::from(!project_directory.is_empty())
}

pub fn normalize_openai_base_url(input: &str) -> Result<String, String> {
    normalize_openai_base_url_for_locale(input, Locale::En)
}

fn normalize_openai_base_url_for_locale(input: &str, locale: Locale) -> Result<String, String> {
    let trimmed = input.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(match locale {
            Locale::En => "Enter a Base URL.".into(),
            Locale::ZhCn => "请输入 Base URL。".into(),
        });
    }
    let mut url = Url::parse(trimmed).map_err(|_| match locale {
        Locale::En => "Base URL must be a complete http:// or https:// URL.".to_owned(),
        Locale::ZhCn => "Base URL 必须是完整的 http:// 或 https:// 地址。".to_owned(),
    })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(match locale {
            Locale::En => "Base URL must not contain a username or password.".into(),
            Locale::ZhCn => "Base URL 不能包含用户名或密码。".into(),
        });
    }
    match (url.scheme(), url.host_str()) {
        ("https", Some(_)) => {}
        ("http", Some(host)) if is_loopback_host(host) => {}
        ("http", Some(_)) => {
            return Err(match locale {
                Locale::En => {
                    "Use HTTPS for remote providers. HTTP is allowed only for a local provider."
                        .into()
                }
                Locale::ZhCn => "远程服务商请使用 HTTPS；仅本地服务商允许使用 HTTP。".into(),
            });
        }
        _ => {
            return Err(match locale {
                Locale::En => "Base URL must use http:// or https://.".into(),
                Locale::ZhCn => "Base URL 必须使用 http:// 或 https://。".into(),
            });
        }
    }
    url.set_query(None);
    url.set_fragment(None);
    let clean_path = url.path().trim_end_matches('/');
    let normalized_path = if clean_path.to_ascii_lowercase().ends_with("/v1") {
        clean_path.to_owned()
    } else {
        let parts: Vec<&str> = clean_path.split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            "/v1".to_owned()
        } else {
            format!("/{}/v1", parts.join("/"))
        }
    };
    url.set_path(&normalized_path);
    Ok(url.to_string().trim_end_matches('/').to_owned())
}

pub fn default_project_directory(env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let home = resolved_home(env);
    home.join("Documents")
        .join("PrismVesicle")
        .join("MyFirstProject")
}

pub fn resolve_project_path(input: &str, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    let trimmed = input.trim();
    let expanded = if trimmed == "~" {
        resolved_home(env)
    } else if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        resolved_home(env).join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    if expanded.is_absolute() {
        clean_path(&expanded)
    } else {
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        clean_path(&base.join(expanded))
    }
}

fn resolved_home(env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    env("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| env("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn clean_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host.trim_matches(|ch| ch == '[' || ch == ']');
    bare.eq_ignore_ascii_case("localhost") || bare == "127.0.0.1" || bare == "::1"
}

fn base_choice_items(state: &SetupState, locale: Locale) -> Vec<SetupChoiceItem> {
    let item = |label: &str, detail: Option<&str>| SetupChoiceItem {
        label: label.to_owned(),
        detail: detail.map(str::to_owned),
    };
    match state.step {
        SetupStep::Welcome => match locale {
            Locale::En => vec![
                item("Begin guided setup", Some("No configuration files to edit")),
                item("Exit", Some("You can reopen Setup from the Start Menu")),
            ],
            Locale::ZhCn => vec![
                item("开始引导配置", Some("无需手动编辑配置文件")),
                item("退出", Some("稍后可随时重新打开引导配置")),
            ],
        },
        SetupStep::ProviderProtocol => SetupProviderPreset::ALL
            .into_iter()
            .map(|preset| item(preset.label(locale), Some(preset.detail(locale))))
            .collect(),
        SetupStep::DiscoveryError => match locale {
            Locale::En => vec![
                item("Retry model discovery", None),
                item("Edit Base URL", None),
                item(
                    "Add a model manually",
                    Some("Continue even when /models is unavailable"),
                ),
            ],
            Locale::ZhCn => vec![
                item("重试模型发现", None),
                item("编辑 Base URL", None),
                item("手动添加模型", Some("即使 /models 不可用也可继续")),
            ],
        },
        SetupStep::DefaultModel => state
            .selected_models
            .iter()
            .map(|model| SetupChoiceItem {
                label: model.clone(),
                detail: None,
            })
            .collect(),
        SetupStep::TavilyChoice => match locale {
            Locale::En => vec![
                item("Skip for now", Some("Web research can be added later")),
                item("Configure Tavily", Some("Add optional web research tools")),
            ],
            Locale::ZhCn => vec![
                item("暂时跳过", Some("网页检索可稍后再配置")),
                item("配置 Tavily", Some("添加可选的网页检索工具")),
            ],
        },
        SetupStep::McpChoice => match locale {
            Locale::En => vec![
                item("Skip for now", Some("MCP servers can be added later")),
                item("Add an MCP server", Some("Streamable HTTP")),
            ],
            Locale::ZhCn => vec![
                item("暂时跳过", Some("MCP 服务器可稍后再添加")),
                item("添加 MCP 服务器", Some("Streamable HTTP")),
            ],
        },
        SetupStep::McpAuth => match locale {
            Locale::En => vec![
                item("No authentication", None),
                item("Bearer token", Some("Authorization: Bearer ...")),
                item("Custom header", Some("For X-API-Key and similar services")),
            ],
            Locale::ZhCn => vec![
                item("无需认证", None),
                item("Bearer 令牌", Some("Authorization: Bearer ...")),
                item("自定义请求头", Some("适用于 X-API-Key 等服务")),
            ],
        },
        SetupStep::McpResult => {
            let has_err = !state.mcp_test_error.is_empty();
            match locale {
                Locale::En => vec![
                    item(
                        if has_err {
                            "Save server anyway"
                        } else {
                            "Save server and continue"
                        },
                        has_err
                            .then_some("The failed connection is recorded only after this choice"),
                    ),
                    item("Retry test", None),
                    item("Edit server URL", None),
                ],
                Locale::ZhCn => vec![
                    item(
                        if has_err {
                            "仍保存该服务器"
                        } else {
                            "保存服务器并继续"
                        },
                        has_err.then_some("仅在选择此项后才会写入连接失败的服务器"),
                    ),
                    item("重试测试", None),
                    item("编辑服务器 URL", None),
                ],
            }
        }
        SetupStep::McpMore => {
            let count = state.mcp_servers.len();
            match locale {
                Locale::En => vec![
                    SetupChoiceItem {
                        label: "Continue".into(),
                        detail: Some(format!("{count} MCP server(s) ready")),
                    },
                    item("Add another MCP server", None),
                ],
                Locale::ZhCn => vec![
                    SetupChoiceItem {
                        label: "继续".into(),
                        detail: Some(format!("已准备 {count} 个 MCP 服务器")),
                    },
                    item("再添加一个 MCP 服务器", None),
                ],
            }
        }
        SetupStep::Permissions => SetupPermissionChoice::ALL
            .into_iter()
            .map(|opt| item(opt.label(locale), Some(opt.detail(locale))))
            .collect(),
        SetupStep::ProjectChoice => match locale {
            Locale::En => vec![
                item(
                    "Skip project selection",
                    Some("Launch projects later with vesicle ."),
                ),
                item(
                    "Choose a folder for the first launch",
                    Some("Used once; never pinned"),
                ),
            ],
            Locale::ZhCn => vec![
                item("跳过项目选择", Some("稍后可在任意项目目录运行 vesicle .")),
                item("为首次启动选择文件夹", Some("仅使用一次；不会全局固定")),
            ],
        },
        SetupStep::Review => {
            let has_project = !state.project_directory.is_empty();
            let mut items = match locale {
                Locale::En => vec![
                    item(
                        "Save configuration",
                        Some("Existing files receive timestamped backups"),
                    ),
                    item(
                        if has_project {
                            "Change one-time launch folder"
                        } else {
                            "Choose a one-time launch folder"
                        },
                        None,
                    ),
                ],
                Locale::ZhCn => vec![
                    item("保存配置", Some("已有文件会自动创建带时间戳的备份")),
                    item(
                        if has_project {
                            "更改一次性启动文件夹"
                        } else {
                            "选择一次性启动文件夹"
                        },
                        None,
                    ),
                ],
            };
            if has_project {
                items.push(match locale {
                    Locale::En => item(
                        "Skip the one-time launch",
                        Some("No project is saved globally"),
                    ),
                    Locale::ZhCn => item("跳过一次性启动", Some("不会全局保存任何项目")),
                });
            }
            items
        }
        SetupStep::Complete => {
            if !state.project_directory.is_empty() {
                match locale {
                    Locale::En => vec![
                        SetupChoiceItem {
                            label: "Launch this folder once".into(),
                            detail: Some(state.project_directory.clone()),
                        },
                        item("Exit Setup", Some("Later, run vesicle . in a project")),
                    ],
                    Locale::ZhCn => vec![
                        SetupChoiceItem {
                            label: "一次性启动此文件夹".into(),
                            detail: Some(state.project_directory.clone()),
                        },
                        item("退出引导配置", Some("稍后可在项目目录中运行 vesicle .")),
                    ],
                }
            } else {
                match locale {
                    Locale::En => vec![item(
                        "Exit Setup",
                        Some("Run vesicle . from any project folder"),
                    )],
                    Locale::ZhCn => {
                        vec![item("退出引导配置", Some("在任意项目目录中运行 vesicle ."))]
                    }
                }
            }
        }
        SetupStep::SaveError => match locale {
            Locale::En => vec![
                item("Retry save", None),
                item("Back to review", None),
                item("Exit without changes", None),
            ],
            Locale::ZhCn => vec![
                item("重试保存", None),
                item("返回确认页", None),
                item("不保存并退出", None),
            ],
        },
        _ => Vec::new(),
    }
}

fn submit_input(
    mut state: SetupState,
    raw_value: &str,
    env: &dyn Fn(&str) -> Option<String>,
    locale: Locale,
) -> SetupTransition {
    let value = raw_value.trim();
    match state.step {
        SetupStep::BaseUrl => match normalize_openai_base_url_for_locale(value, locale) {
            Ok(normalized) => {
                let status = match locale {
                    Locale::En => format!("Models will be requested from {normalized}/models."),
                    Locale::ZhCn => format!("将向 {normalized}/models 请求可用模型列表。"),
                };
                state.base_url = normalized;
                unchanged(enter_input(
                    state,
                    SetupStep::ApiKey,
                    "",
                    Some(status),
                    locale,
                ))
            }
            Err(error) => unchanged(with_error_status(state, error)),
        },
        SetupStep::ApiKey => {
            if value.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => "API key is required.".into(),
                        Locale::ZhCn => "必须输入 API 密钥。".into(),
                    },
                ));
            }
            state.api_key = value.to_owned();
            begin_discovery(state, locale)
        }
        SetupStep::AddModel => {
            if value.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => "Enter an exact model id.".into(),
                        Locale::ZhCn => "请输入准确的模型 ID。".into(),
                    },
                ));
            }
            let mut models_set: BTreeSet<String> = state.models.into_iter().collect();
            models_set.insert(value.to_owned());
            let models: Vec<String> = models_set.into_iter().collect();
            if !state.selected_models.iter().any(|entry| entry == value) {
                state.selected_models.push(value.to_owned());
            }
            let selected_index = models.iter().position(|entry| entry == value).unwrap_or(0);
            state.models = models;
            state.step = SetupStep::Models;
            state.selected_index = selected_index;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => format!("Added and selected {value}."),
                Locale::ZhCn => format!("已添加并选中 {value}。"),
            };
            unchanged(state)
        }
        SetupStep::TavilyKey => {
            if value.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => "Enter a Tavily API key, or press Esc to skip.".into(),
                        Locale::ZhCn => "请输入 Tavily API 密钥，或按 Esc 跳过。".into(),
                    },
                ));
            }
            state.tavily_api_key = value.to_owned();
            state.step = SetupStep::McpChoice;
            state.selected_index = 0;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => "Tavily will be available to the ETL and Evaluate engines.".into(),
                Locale::ZhCn => "Tavily 将对 ETL 与 Evaluate 引擎可用。".into(),
            };
            unchanged(state)
        }
        SetupStep::McpName => {
            if value.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => "Enter a short name for this MCP server.".into(),
                        Locale::ZhCn => "请为此 MCP 服务器输入简短名称。".into(),
                    },
                ));
            }
            state.mcp_draft.name = value.to_owned();
            unchanged(enter_input(state, SetupStep::McpUrl, "", None, locale))
        }
        SetupStep::McpUrl => match Url::parse(value) {
            Ok(url) if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() => {
                state.mcp_draft.url = url.to_string();
                state.step = SetupStep::McpAuth;
                state.selected_index = 0;
                state.status_is_error = false;
                state.status = match locale {
                    Locale::En => "Choose how this MCP server authenticates.".into(),
                    Locale::ZhCn => "选择此 MCP 服务器的认证方式。".into(),
                };
                unchanged(state)
            }
            _ => unchanged(with_error_status(
                state,
                match locale {
                    Locale::En => "MCP URL must use http:// or https://.".into(),
                    Locale::ZhCn => "MCP URL 必须使用 http:// 或 https://。".into(),
                },
            )),
        },
        SetupStep::McpHeader => {
            if value.is_empty()
                || !value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => {
                            "Header name may contain letters, numbers, and hyphens.".into()
                        }
                        Locale::ZhCn => "请求头名称只能包含字母、数字和连字符。".into(),
                    },
                ));
            }
            state.mcp_draft.header_name = Some(value.to_owned());
            unchanged(enter_input(state, SetupStep::McpSecret, "", None, locale))
        }
        SetupStep::McpSecret => {
            if value.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => "Authentication secret is required.".into(),
                        Locale::ZhCn => "必须输入认证密钥。".into(),
                    },
                ));
            }
            state.mcp_draft.secret = Some(value.to_owned());
            state.step = SetupStep::McpEngines;
            state.selected_index = 0;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => "Space toggles Engines; Enter tests the server.".into(),
                Locale::ZhCn => "空格切换引擎；Enter 测试服务器连接。".into(),
            };
            unchanged(state)
        }
        SetupStep::Project => {
            if value.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => {
                            "Enter a folder for the one-time launch, or press Esc to skip it."
                                .into()
                        }
                        Locale::ZhCn => "请输入一次性启动文件夹，或按 Esc 跳过。".into(),
                    },
                ));
            }
            state.project_directory = resolve_project_path(value, env)
                .to_string_lossy()
                .into_owned();
            state.step = SetupStep::Review;
            state.selected_index = 0;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => "Review the choices, then save them together.".into(),
                Locale::ZhCn => "核对以下配置，随后一次性保存。".into(),
            };
            unchanged(state)
        }
        _ => unchanged(state),
    }
}

fn choose_current(
    mut state: SetupState,
    env: &dyn Fn(&str) -> Option<String>,
    locale: Locale,
) -> SetupTransition {
    let index = state.selected_index;
    let total_choices = setup_choice_items(&state, locale).len();
    if setup_choice_supports_back(state.step) && total_choices > 0 && index == total_choices - 1 {
        return unchanged(go_back(state, locale));
    }
    match state.step {
        SetupStep::Welcome => {
            if index == 0 {
                state.step = SetupStep::ProviderProtocol;
                state.selected_index = state.provider_preset.index();
                state.status_is_error = false;
                state.status = match locale {
                    Locale::En => "Choose an explicit wire protocol; Vesicle never infers one from the URL or model name.".into(),
                    Locale::ZhCn => "请明确选择通信协议；Vesicle 不会根据 URL 或模型名称猜测协议。".into(),
                };
                unchanged(state)
            } else {
                SetupTransition {
                    state,
                    effect: None,
                    completion: Some(SetupCompletion {
                        launch: false,
                        project_directory: None,
                        write_result: None,
                    }),
                }
            }
        }
        SetupStep::ProviderProtocol => {
            state.provider_preset = SetupProviderPreset::from_index(index);
            let existing_url = state.base_url.clone();
            unchanged(enter_input(
                state,
                SetupStep::BaseUrl,
                &existing_url,
                None,
                locale,
            ))
        }
        SetupStep::DiscoveryError => match index {
            0 => begin_discovery(state, locale),
            1 => {
                let url = state.base_url.clone();
                unchanged(enter_input(state, SetupStep::BaseUrl, &url, None, locale))
            }
            _ => {
                state.models.clear();
                state.selected_models.clear();
                unchanged(enter_input(state, SetupStep::AddModel, "", None, locale))
            }
        },
        SetupStep::DefaultModel => {
            let Some(model) = state.selected_models.get(index).cloned() else {
                return unchanged(state);
            };
            state.default_model = model;
            state.step = SetupStep::TavilyChoice;
            state.selected_index = 0;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => "Tavily web research is optional and can be configured later.".into(),
                Locale::ZhCn => "Tavily 网页检索为可选项，稍后也可随时配置。".into(),
            };
            unchanged(state)
        }
        SetupStep::TavilyChoice => {
            if index == 0 {
                state.tavily_api_key.clear();
                state.step = SetupStep::McpChoice;
                state.selected_index = 0;
                state.status_is_error = false;
                unchanged(state)
            } else {
                unchanged(enter_input(state, SetupStep::TavilyKey, "", None, locale))
            }
        }
        SetupStep::McpChoice => {
            if index == 0 {
                state.step = SetupStep::Permissions;
                state.selected_index = state.permission_mode.index();
                state.status_is_error = false;
                state.status = match locale {
                    Locale::En => "Choose how often Vesicle should ask before using tools.".into(),
                    Locale::ZhCn => "选择 Vesicle 调用工具前的确认频率。".into(),
                };
                unchanged(state)
            } else {
                state.mcp_draft = SetupMcpServer::empty_draft();
                unchanged(enter_input(state, SetupStep::McpName, "", None, locale))
            }
        }
        SetupStep::McpAuth => {
            let auth = SetupMcpAuth::from_index(index);
            state.mcp_draft.auth = auth;
            match auth {
                SetupMcpAuth::None => {
                    state.mcp_draft.header_name = None;
                    state.mcp_draft.secret = None;
                    state.step = SetupStep::McpEngines;
                    state.selected_index = 0;
                    state.status_is_error = false;
                    state.status = match locale {
                        Locale::En => "Space toggles Engines; Enter tests the server.".into(),
                        Locale::ZhCn => "空格切换引擎；Enter 测试服务器连接。".into(),
                    };
                    unchanged(state)
                }
                SetupMcpAuth::Bearer => {
                    state.mcp_draft.header_name = None;
                    unchanged(enter_input(state, SetupStep::McpSecret, "", None, locale))
                }
                SetupMcpAuth::CustomHeader => {
                    let default_header = state
                        .mcp_draft
                        .header_name
                        .clone()
                        .unwrap_or_else(|| "X-API-Key".into());
                    unchanged(enter_input(
                        state,
                        SetupStep::McpHeader,
                        &default_header,
                        None,
                        locale,
                    ))
                }
            }
        }
        SetupStep::McpResult => match index {
            0 => {
                let draft = state.mcp_draft.clone();
                state.mcp_servers.push(draft);
                state.step = SetupStep::McpMore;
                state.selected_index = 0;
                state.status_is_error = false;
                state.status = match locale {
                    Locale::En => {
                        "The server will be written when Setup saves all configuration.".into()
                    }
                    Locale::ZhCn => "该服务器将在最后保存配置时一并写入。".into(),
                };
                unchanged(state)
            }
            1 => begin_mcp_test(state, locale),
            _ => {
                let url = state.mcp_draft.url.clone();
                unchanged(enter_input(state, SetupStep::McpUrl, &url, None, locale))
            }
        },
        SetupStep::McpMore => {
            if index == 0 {
                state.step = SetupStep::Permissions;
                state.selected_index = state.permission_mode.index();
                state.status_is_error = false;
                state.status = match locale {
                    Locale::En => "Choose how often Vesicle should ask before using tools.".into(),
                    Locale::ZhCn => "选择 Vesicle 调用工具前的确认频率。".into(),
                };
                unchanged(state)
            } else {
                state.mcp_draft = SetupMcpServer::empty_draft();
                unchanged(enter_input(state, SetupStep::McpName, "", None, locale))
            }
        }
        SetupStep::Permissions => {
            state.permission_mode = SetupPermissionChoice::from_index(index);
            state.step = SetupStep::ProjectChoice;
            state.selected_index = 0;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => {
                    "Project selection is optional and is never saved as a global default.".into()
                }
                Locale::ZhCn => "项目选择为可选项，绝不会保存为全局默认项目。".into(),
            };
            unchanged(state)
        }
        SetupStep::ProjectChoice => {
            if index == 0 {
                state.project_directory.clear();
                state.step = SetupStep::Review;
                state.selected_index = 0;
                state.status_is_error = false;
                state.status = match locale {
                    Locale::En => {
                        "No project will be pinned. Launch Vesicle from any folder with vesicle ."
                            .into()
                    }
                    Locale::ZhCn => {
                        "不会固定任何项目。稍后可在任意文件夹中运行 vesicle . 启动。".into()
                    }
                };
                unchanged(state)
            } else {
                state.project_input_return_step = ProjectInputReturnStep::ProjectChoice;
                let suggested = if state.project_directory.is_empty() {
                    default_project_directory(env)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    state.project_directory.clone()
                };
                let hint = match locale {
                    Locale::En => {
                        "This folder is used for the first launch only and is not saved globally."
                            .into()
                    }
                    Locale::ZhCn => "该文件夹仅用于本次首次启动，不会全局保存。".into(),
                };
                unchanged(enter_input(
                    state,
                    SetupStep::Project,
                    &suggested,
                    Some(hint),
                    locale,
                ))
            }
        }
        SetupStep::Review => match index {
            0 => begin_save(state, locale),
            1 => {
                state.project_input_return_step = ProjectInputReturnStep::Review;
                let suggested = if state.project_directory.is_empty() {
                    default_project_directory(env)
                        .to_string_lossy()
                        .into_owned()
                } else {
                    state.project_directory.clone()
                };
                unchanged(enter_input(
                    state,
                    SetupStep::Project,
                    &suggested,
                    None,
                    locale,
                ))
            }
            _ => {
                state.project_directory.clear();
                state.selected_index = 0;
                state.status_is_error = false;
                state.status = match locale {
                    Locale::En => {
                        "The one-time first launch was removed; no project will be pinned.".into()
                    }
                    Locale::ZhCn => "已取消一次性首次启动；不会固定任何项目。".into(),
                };
                unchanged(state)
            }
        },
        SetupStep::Complete => {
            let launch = !state.project_directory.is_empty() && index == 0;
            let completion = SetupCompletion {
                launch,
                project_directory: launch.then(|| PathBuf::from(&state.project_directory)),
                write_result: state.write_result.clone(),
            };
            SetupTransition {
                state,
                effect: None,
                completion: Some(completion),
            }
        }
        SetupStep::SaveError => match index {
            0 => begin_save(state, locale),
            1 => unchanged(return_to_choice(state, SetupStep::Review, 0, locale)),
            _ => SetupTransition {
                state,
                effect: None,
                completion: Some(SetupCompletion {
                    launch: false,
                    project_directory: None,
                    write_result: None,
                }),
            },
        },
        _ => unchanged(state),
    }
}

fn continue_multi_select(state: SetupState, locale: Locale) -> SetupTransition {
    match state.step {
        SetupStep::Models => {
            let choices = setup_multi_select_choices(&state.models);
            if setup_multi_select_back_at(&choices, state.selected_index) {
                return unchanged(go_back(state, locale));
            }
            if state.selected_models.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => {
                            "Select at least one model with Space, or press A to add one.".into()
                        }
                        Locale::ZhCn => "请按空格至少选择一个模型，或按 A 手动添加模型。".into(),
                    },
                ));
            }
            unchanged(SetupState {
                selected_index: 0,
                step: SetupStep::DefaultModel,
                status_is_error: false,
                status: match locale {
                    Locale::En => "Choose the model Vesicle should use by default.".into(),
                    Locale::ZhCn => "选择 Vesicle 默认使用的模型。".into(),
                },
                ..state
            })
        }
        SetupStep::McpEngines => {
            let engines: Vec<String> = ENGINE_IDS.iter().map(|id| (*id).to_owned()).collect();
            let choices = setup_multi_select_choices(&engines);
            if setup_multi_select_back_at(&choices, state.selected_index) {
                return unchanged(go_back(state, locale));
            }
            if state.mcp_draft.enabled_engines.is_empty() {
                return unchanged(with_error_status(
                    state,
                    match locale {
                        Locale::En => "Select at least one Engine with Space.".into(),
                        Locale::ZhCn => "请按空格至少选择一个引擎。".into(),
                    },
                ));
            }
            begin_mcp_test(state, locale)
        }
        _ => unchanged(state),
    }
}

fn toggle_multi_value(mut state: SetupState) -> SetupState {
    match state.step {
        SetupStep::Models => {
            let choices = setup_multi_select_choices(&state.models);
            if let Some(model) = setup_multi_select_value_at(&choices, state.selected_index) {
                if let Some(pos) = state.selected_models.iter().position(|m| m == model) {
                    state.selected_models.remove(pos);
                } else {
                    state.selected_models.push(model.clone());
                }
            }
            state
        }
        SetupStep::McpEngines => {
            let engines: Vec<String> = ENGINE_IDS.iter().map(|id| (*id).to_owned()).collect();
            let choices = setup_multi_select_choices(&engines);
            if let Some(engine) = setup_multi_select_value_at(&choices, state.selected_index) {
                if let Some(pos) = state
                    .mcp_draft
                    .enabled_engines
                    .iter()
                    .position(|e| e == engine)
                {
                    state.mcp_draft.enabled_engines.remove(pos);
                } else {
                    state.mcp_draft.enabled_engines.push(engine.clone());
                }
            }
            state
        }
        _ => state,
    }
}

fn begin_discovery(mut state: SetupState, locale: Locale) -> SetupTransition {
    state.step = SetupStep::Discovering;
    state.status_is_error = false;
    state.status = match locale {
        Locale::En => "Contacting the provider without saving the API key yet...".into(),
        Locale::ZhCn => "正在联系服务商获取模型列表（尚未保存 API 密钥）...".into(),
    };
    let effect = SetupEffect::DiscoverModels {
        base_url: state.base_url.clone(),
        api_key: state.api_key.clone(),
    };
    SetupTransition {
        state,
        effect: Some(effect),
        completion: None,
    }
}

fn begin_mcp_test(mut state: SetupState, locale: Locale) -> SetupTransition {
    state.step = SetupStep::McpTesting;
    state.mcp_test_result = None;
    state.mcp_test_error.clear();
    state.status_is_error = false;
    state.status = match locale {
        Locale::En => "Initializing the MCP server and requesting its tool list...".into(),
        Locale::ZhCn => "正在连接 MCP 服务器并获取工具列表...".into(),
    };
    let effect = SetupEffect::TestMcp {
        server: state.mcp_draft.clone(),
    };
    SetupTransition {
        state,
        effect: Some(effect),
        completion: None,
    }
}

fn begin_save(mut state: SetupState, locale: Locale) -> SetupTransition {
    state.step = SetupStep::Saving;
    state.status_is_error = false;
    state.status = match locale {
        Locale::En => "Validating and saving user configuration with backups...".into(),
        Locale::ZhCn => "正在校验并保存配置（已有文件将自动备份）...".into(),
    };
    let configuration = SetupConfiguration {
        provider_preset: Some(state.provider_preset),
        base_url: state.base_url.clone(),
        api_key: state.api_key.clone(),
        model_ids: state.selected_models.clone(),
        default_model: state.default_model.clone(),
        tavily_api_key: (!state.tavily_api_key.is_empty()).then(|| state.tavily_api_key.clone()),
        mcp_servers: state.mcp_servers.clone(),
        permission_mode: state.permission_mode,
        project_directory: (!state.project_directory.is_empty())
            .then(|| state.project_directory.clone()),
    };
    SetupTransition {
        state,
        effect: Some(SetupEffect::SaveConfiguration { configuration }),
        completion: None,
    }
}

fn apply_effect_result(
    mut state: SetupState,
    result: SetupEffectResult,
    locale: Locale,
) -> SetupState {
    match result {
        SetupEffectResult::DiscoverySucceeded(output) => {
            let count = output.models.len();
            state.base_url = output.base_url;
            state.selected_models = output
                .models
                .first()
                .map(|first| vec![first.clone()])
                .unwrap_or_default();
            state.models = output.models;
            state.selected_index = 0;
            state.step = SetupStep::Models;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => {
                    format!("Found {count} models. Space toggles; A adds an exact model id.")
                }
                Locale::ZhCn => {
                    format!("发现 {count} 个模型。按空格切换选择；按 A 手动添加模型 ID。")
                }
            };
            state
        }
        SetupEffectResult::DiscoveryFailed(error) => {
            state.step = SetupStep::DiscoveryError;
            state.selected_index = 0;
            state.status_is_error = true;
            state.status = error;
            state
        }
        SetupEffectResult::McpTestSucceeded(output) => {
            let count = output.tool_count;
            state.mcp_test_result = Some(output);
            state.mcp_test_error.clear();
            state.step = SetupStep::McpResult;
            state.selected_index = 0;
            state.status_is_error = false;
            state.status = match locale {
                Locale::En => format!("Connected successfully; discovered {count} tools."),
                Locale::ZhCn => format!("连接成功，发现 {count} 个工具。"),
            };
            state
        }
        SetupEffectResult::McpTestFailed(error) => {
            state.mcp_test_result = None;
            state.mcp_test_error = error;
            state.step = SetupStep::McpResult;
            state.selected_index = 0;
            state.status_is_error = true;
            state.status = match locale {
                Locale::En => {
                    "The MCP test failed. You may edit, retry, or explicitly save it anyway.".into()
                }
                Locale::ZhCn => "MCP 连接测试失败。你可以编辑、重试，或明确选择仍保存。".into(),
            };
            state
        }
        SetupEffectResult::SaveSucceeded(output) => {
            let backup_count = output.backups.len();
            state.write_result = Some(output);
            state.step = SetupStep::Complete;
            state.selected_index = 0;
            state.status_is_error = false;
            state.status = match (locale, backup_count > 0) {
                (Locale::En, true) => {
                    format!("Saved successfully and created {backup_count} backups.")
                }
                (Locale::En, false) => {
                    "Saved successfully. Prism Vesicle is ready to launch.".into()
                }
                (Locale::ZhCn, true) => format!("保存成功，并创建了 {backup_count} 个备份文件。"),
                (Locale::ZhCn, false) => "保存成功，Prism Vesicle 已准备就绪。".into(),
            };
            state
        }
        SetupEffectResult::SaveFailed(error) => {
            state.step = SetupStep::SaveError;
            state.selected_index = 0;
            state.status_is_error = true;
            state.status = error;
            state
        }
    }
}

fn go_back(state: SetupState, locale: Locale) -> SetupState {
    match state.step {
        SetupStep::ProviderProtocol => return_to_choice(state, SetupStep::Welcome, 0, locale),
        SetupStep::BaseUrl => {
            let idx = state.provider_preset.index();
            return_to_choice(state, SetupStep::ProviderProtocol, idx, locale)
        }
        SetupStep::ApiKey => {
            let url = state.base_url.clone();
            enter_input(state, SetupStep::BaseUrl, &url, None, locale)
        }
        SetupStep::AddModel => return_to_choice(state, SetupStep::Models, 0, locale),
        SetupStep::TavilyKey => return_to_choice(state, SetupStep::TavilyChoice, 1, locale),
        SetupStep::McpName => return_to_choice(state, SetupStep::McpChoice, 1, locale),
        SetupStep::McpUrl => {
            let name = state.mcp_draft.name.clone();
            enter_input(state, SetupStep::McpName, &name, None, locale)
        }
        SetupStep::McpHeader | SetupStep::McpSecret => {
            let idx = state.mcp_draft.auth.index();
            return_to_choice(state, SetupStep::McpAuth, idx, locale)
        }
        SetupStep::Project => {
            let target = match state.project_input_return_step {
                ProjectInputReturnStep::ProjectChoice => SetupStep::ProjectChoice,
                ProjectInputReturnStep::Review => SetupStep::Review,
            };
            let idx = match state.project_input_return_step {
                ProjectInputReturnStep::ProjectChoice => 1,
                ProjectInputReturnStep::Review => 1,
            };
            return_to_choice(state, target, idx, locale)
        }
        SetupStep::DiscoveryError | SetupStep::Models => {
            enter_input(state, SetupStep::ApiKey, "", None, locale)
        }
        SetupStep::DefaultModel => {
            let idx = state
                .models
                .iter()
                .position(|model| model == &state.default_model)
                .unwrap_or(0);
            return_to_choice(state, SetupStep::Models, idx, locale)
        }
        SetupStep::TavilyChoice => {
            let idx = state
                .selected_models
                .iter()
                .position(|model| model == &state.default_model)
                .unwrap_or(0);
            return_to_choice(state, SetupStep::DefaultModel, idx, locale)
        }
        SetupStep::McpChoice => {
            let idx = usize::from(!state.tavily_api_key.is_empty());
            return_to_choice(state, SetupStep::TavilyChoice, idx, locale)
        }
        SetupStep::McpAuth => {
            let url = state.mcp_draft.url.clone();
            enter_input(state, SetupStep::McpUrl, &url, None, locale)
        }
        SetupStep::McpEngines => {
            let idx = state.mcp_draft.auth.index();
            return_to_choice(state, SetupStep::McpAuth, idx, locale)
        }
        SetupStep::McpResult => {
            let url = state.mcp_draft.url.clone();
            enter_input(state, SetupStep::McpUrl, &url, None, locale)
        }
        SetupStep::McpMore | SetupStep::Permissions => {
            return_to_choice(state, SetupStep::McpChoice, 0, locale)
        }
        SetupStep::ProjectChoice => {
            let idx = state.permission_mode.index();
            return_to_choice(state, SetupStep::Permissions, idx, locale)
        }
        SetupStep::Review => {
            let idx = setup_review_back_index(&state.project_directory);
            return_to_choice(state, SetupStep::ProjectChoice, idx, locale)
        }
        SetupStep::SaveError => return_to_choice(state, SetupStep::Review, 0, locale),
        _ => state,
    }
}

fn enter_input(
    mut state: SetupState,
    step: SetupStep,
    value: &str,
    status: Option<String>,
    locale: Locale,
) -> SetupState {
    state.input = SetupInputState::new(value);
    state.step = step;
    state.status_is_error = false;
    state.status = status.unwrap_or_else(|| input_hint(step, locale).to_owned());
    state
}

fn return_to_choice(
    mut state: SetupState,
    step: SetupStep,
    preferred_index: usize,
    locale: Locale,
) -> SetupState {
    state.step = step;
    let count = setup_selection_count(&state, locale);
    state.selected_index = if count == 0 {
        0
    } else if preferred_index < count {
        preferred_index
    } else {
        0
    };
    state.status_is_error = false;
    state
}

fn with_error_status(mut state: SetupState, status: String) -> SetupState {
    state.status = status;
    state.status_is_error = true;
    state
}

fn unchanged(state: SetupState) -> SetupTransition {
    SetupTransition {
        state,
        effect: None,
        completion: None,
    }
}

fn input_hint(step: SetupStep, locale: Locale) -> &'static str {
    if is_setup_secret_step(step) {
        return match locale {
            Locale::En => "Input is masked. Enter continues; Esc goes back without saving.",
            Locale::ZhCn => "输入内容已掩码隐藏。按 Enter 继续；按 Esc 返回且不保存。",
        };
    }
    match (locale, step) {
        (Locale::En, SetupStep::BaseUrl) => {
            "Enter the API base. A missing /v1 suffix is added automatically."
        }
        (Locale::ZhCn, SetupStep::BaseUrl) => "请输入 API 基础地址；缺少 /v1 后缀时会自动补全。",
        (Locale::En, SetupStep::Project) => {
            "The folder is created when Setup saves; it is never saved as a global project."
        }
        (Locale::ZhCn, SetupStep::Project) => "该文件夹将在保存时创建，且绝不会保存为全局项目。",
        (Locale::En, _) => "Enter continues; Esc goes back.",
        (Locale::ZhCn, _) => "按 Enter 继续；按 Esc 返回。",
    }
}

fn wrap_index(current: usize, delta: isize, length: usize) -> usize {
    if length == 0 {
        return 0;
    }
    let len = length as isize;
    let cur = (current % length) as isize;
    (((cur + delta) % len) + len) as usize % length
}
