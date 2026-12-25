//! Host-executed Tavily web tools (`web_search`, `web_fetch`, `web_map`,
//! `web_crawl`, `web_research`) and built-in web search mutual exclusion
//! matching `src/core/tools/web/*` and `src/core/agent-loop/{tool-surface,web-search-state}.ts`.

pub mod definitions;
pub mod fetch;
pub mod map_crawl;
pub(crate) mod normalization;
pub mod research;
pub mod search;
pub mod surface;
pub mod tavily_client;

use std::{collections::HashMap, time::Duration};

use serde::{Deserialize, Serialize};
use vesicle_compact::ToolCall;

use crate::{
    types::CancelToken,
    web_tools::{
        fetch::execute_web_fetch_tool,
        map_crawl::{execute_web_crawl_tool, execute_web_map_tool},
        research::execute_web_research_tool,
        search::execute_web_search_tool,
        tavily_client::{
            DEFAULT_TAVILY_BASE_URL, DEFAULT_TAVILY_CONNECT_TIMEOUT,
            DEFAULT_TAVILY_REQUEST_TIMEOUT, load_tavily_api_key,
        },
    },
};

pub use definitions::{
    tavily_tool_definition_by_name, tavily_tool_definitions, web_crawl_tool_definition,
    web_fetch_tool_definition, web_map_tool_definition, web_research_tool_definition,
    web_search_tool_definition,
};
pub use surface::{
    ResolvedWebSearchSurface, TAVILY_TOOL_NAMES, WebSearchConfigView, WebSearchSurfaceOptions,
    clear_session_web_search_override, effective_web_search_enabled,
    engine_allows_builtin_web_search, filter_tavily_tools, is_tavily_tool_name,
    read_session_web_search_override, resolve_web_search_surface, set_session_web_search_override,
    web_search_supported,
};
pub use tavily_client::{
    TAVILY_API_KEY_ENV, load_tavily_api_key_from_dotenv, load_tavily_api_key_from_host,
};

const DEFAULT_RESEARCH_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// Structured persisted web tool metadata matching `WebToolEvent` in `src/core/tools/types.ts`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebToolEvent {
    #[serde(rename_all = "camelCase")]
    WebSearch {
        provider: String,
        query: String,
        result_count: usize,
        urls: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    WebFetch {
        provider: String,
        urls: Vec<String>,
        chars: usize,
        truncated: bool,
    },
    #[serde(rename_all = "camelCase")]
    WebMap {
        provider: String,
        url: String,
        result_count: usize,
        urls: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    WebCrawl {
        provider: String,
        url: String,
        page_count: usize,
        urls: Vec<String>,
        chars: usize,
        truncated: bool,
    },
    #[serde(rename_all = "camelCase")]
    WebResearch {
        provider: String,
        input: String,
        request_id: String,
        source_count: usize,
        urls: Vec<String>,
        chars: usize,
        truncated: bool,
    },
}

/// Result returned by executing one Tavily host web tool.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebToolExecutionResult {
    pub call_id: String,
    pub name: String,
    pub ok: bool,
    pub content: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_event: Option<WebToolEvent>,
}

impl WebToolExecutionResult {
    pub fn success(
        call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
        web_event: WebToolEvent,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            ok: true,
            content: content.into(),
            cancelled: false,
            web_event: Some(web_event),
        }
    }

    pub fn failure(
        call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            ok: false,
            content: content.into(),
            cancelled: false,
            web_event: None,
        }
    }

    pub fn cancelled(call_id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            call_id: call_id.into(),
            name: name.into(),
            ok: false,
            content: "Web tool execution was cancelled.".into(),
            cancelled: true,
            web_event: None,
        }
    }
}

/// Execution options for Tavily host web tools (runtime-only; never serialized).
#[derive(Clone)]
pub struct WebToolExecutionOptions<'a> {
    /// Explicit API key override; when `None`, falls back to `user_file_env` then `process_env`.
    pub api_key: Option<&'a str>,
    pub user_file_env: Option<&'a HashMap<String, String>>,
    pub process_env: Option<&'a HashMap<String, String>>,
    /// Base URL for Tavily API (defaults to `https://api.tavily.com`; overrideable in tests).
    pub base_url: &'a str,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub research_poll_interval: Duration,
    /// Optional overall timeout override for `web_research` polling (for fast deterministic tests).
    pub research_timeout_override: Option<Duration>,
    pub cancel: Option<&'a CancelToken>,
}

impl Default for WebToolExecutionOptions<'_> {
    fn default() -> Self {
        Self {
            api_key: None,
            user_file_env: None,
            process_env: None,
            base_url: DEFAULT_TAVILY_BASE_URL,
            connect_timeout: DEFAULT_TAVILY_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_TAVILY_REQUEST_TIMEOUT,
            research_poll_interval: DEFAULT_RESEARCH_POLL_INTERVAL,
            research_timeout_override: None,
            cancel: None,
        }
    }
}

impl WebToolExecutionOptions<'_> {
    pub(crate) fn resolve_api_key(&self) -> Option<String> {
        if let Some(key) = self.api_key.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(key.to_owned());
        }
        load_tavily_api_key(self.user_file_env, self.process_env)
    }

    pub(crate) fn base_url_trimmed(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }
}

/// Dispatch any of the 5 Tavily host tools (`web_search`, `web_fetch`, `web_map`,
/// `web_crawl`, `web_research`).
pub async fn execute_web_tool(
    call: &ToolCall,
    options: &WebToolExecutionOptions<'_>,
) -> WebToolExecutionResult {
    match call.name.as_str() {
        "web_search" => execute_web_search_tool(call, options).await,
        "web_fetch" => execute_web_fetch_tool(call, options).await,
        "web_map" => execute_web_map_tool(call, options).await,
        "web_crawl" => execute_web_crawl_tool(call, options).await,
        "web_research" => execute_web_research_tool(call, options).await,
        other => WebToolExecutionResult::failure(
            &call.id,
            &call.name,
            format!("Unknown web tool: {other}."),
        ),
    }
}
