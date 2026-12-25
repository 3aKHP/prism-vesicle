//! Built-in web search toggle state and Tavily tool-surface mutual exclusion
//! matching `src/core/agent-loop/web-search-state.ts` and
//! `src/core/agent-loop/tool-surface.ts`.

use std::{
    collections::{HashMap, HashSet},
    sync::{Mutex as StdMutex, OnceLock},
};

use vesicle_compact::ToolDefinition;

use crate::{
    types::{
        ProviderAdapterConfig, ProviderProtocol, ResponsesProfile,
        protocol_admits_builtin_web_search,
    },
    web_tools::definitions::tavily_tool_definition_by_name,
};

/// Host tools backed by the Tavily API; all are hidden when `TAVILY_API_KEY` is absent.
pub const TAVILY_TOOL_NAMES: [&str; 5] = [
    "web_search",
    "web_fetch",
    "web_map",
    "web_crawl",
    "web_research",
];

pub fn is_tavily_tool_name(name: &str) -> bool {
    TAVILY_TOOL_NAMES.contains(&name)
}

/// Structural view of the selected model configuration needed to evaluate
/// provider-native built-in web search eligibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WebSearchConfigView {
    pub protocol: ProviderProtocol,
    pub responses_profile: Option<ResponsesProfile>,
    pub builtin_web_search_capable: bool,
    pub web_search_default: bool,
}

impl From<&ProviderAdapterConfig> for WebSearchConfigView {
    fn from(config: &ProviderAdapterConfig) -> Self {
        Self {
            protocol: config.protocol,
            responses_profile: config.responses_profile,
            builtin_web_search_capable: config.builtin_web_search_capable,
            web_search_default: config.default_web_search,
        }
    }
}

fn session_overrides() -> &'static StdMutex<HashMap<String, bool>> {
    static OVERRIDES: OnceLock<StdMutex<HashMap<String, bool>>> = OnceLock::new();
    OVERRIDES.get_or_init(|| StdMutex::new(HashMap::new()))
}

/// Record a process-local `/websearch` session override.
pub fn set_session_web_search_override(session_id: &str, enabled: bool) {
    session_overrides()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id.to_owned(), enabled);
}

/// Drop a session `/websearch` override (new session, resume, or provider/model switch).
pub fn clear_session_web_search_override(session_id: &str) {
    session_overrides()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session_id);
}

/// Read the active process-local `/websearch` override for a session, if any.
pub fn read_session_web_search_override(session_id: &str) -> Option<bool> {
    session_overrides()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .copied()
}

/// True when both the protocol/profile and the model capability admit built-in web search.
pub const fn web_search_supported(config: &WebSearchConfigView) -> bool {
    config.builtin_web_search_capable
        && protocol_admits_builtin_web_search(config.protocol, config.responses_profile)
}

/// Built-in web search follows the Engine's declared model-visible tool surface.
pub fn engine_allows_builtin_web_search(engine_default_tools: &[String]) -> bool {
    engine_default_tools.iter().any(|name| name == "web_search")
}

/// Effective built-in web search state for a session: session override > model
/// `webSearchDefault` > off. Never enabled unless [`web_search_supported`] is true.
pub fn effective_web_search_enabled(config: &WebSearchConfigView, session_id: &str) -> bool {
    if !web_search_supported(config) {
        return false;
    }
    if let Some(override_val) = read_session_web_search_override(session_id) {
        return override_val;
    }
    config.web_search_default
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WebSearchSurfaceOptions {
    pub builtin_search_enabled: bool,
    pub tavily_configured: bool,
}

#[derive(Clone, Debug)]
pub struct ResolvedWebSearchSurface {
    pub builtin_search_enabled: bool,
    pub tavily_configured: bool,
    pub tavily_tools: Vec<ToolDefinition>,
}

/// Resolve the effective built-in search flag and visible Tavily host tools for
/// a session/engine pair:
/// - `stage` stays strictly tool-less (`builtin_search_enabled = false`, empty `tavily_tools`).
/// - Without `TAVILY_API_KEY` (`tavily_configured = false`), all 5 Tavily tools are hidden.
/// - When `builtin_search_enabled` is true, Tavily `web_search` is suppressed so the
///   model is never offered two competing search paths, while the remaining Tavily
///   URL/research tools (`web_fetch`, `web_map`, `web_crawl`, `web_research`) stay
///   available if declared by the Engine and `tavily_configured` is true.
pub fn resolve_web_search_surface(
    config: &WebSearchConfigView,
    session_id: &str,
    engine_id: &str,
    engine_default_tools: &[String],
    tavily_configured: bool,
) -> ResolvedWebSearchSurface {
    if engine_id == "stage" {
        return ResolvedWebSearchSurface {
            builtin_search_enabled: false,
            tavily_configured,
            tavily_tools: Vec::new(),
        };
    }
    let builtin_search_enabled = engine_allows_builtin_web_search(engine_default_tools)
        && effective_web_search_enabled(config, session_id);
    let options = WebSearchSurfaceOptions {
        builtin_search_enabled,
        tavily_configured,
    };
    let tavily_tools = filter_tavily_tools(engine_id, engine_default_tools, options);
    ResolvedWebSearchSurface {
        builtin_search_enabled,
        tavily_configured,
        tavily_tools,
    }
}

/// Compute the visible Tavily [`ToolDefinition`] list for an Engine under explicit
/// [`WebSearchSurfaceOptions`].
pub fn filter_tavily_tools(
    engine_id: &str,
    engine_default_tools: &[String],
    options: WebSearchSurfaceOptions,
) -> Vec<ToolDefinition> {
    if engine_id == "stage" || !options.tavily_configured {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut tools = Vec::new();
    for name in engine_default_tools {
        if !seen.insert(name.as_str()) {
            continue;
        }
        if !is_tavily_tool_name(name) {
            continue;
        }
        if name == "web_search" && options.builtin_search_enabled {
            continue;
        }
        if let Some(def) = tavily_tool_definition_by_name(name) {
            tools.push(def);
        }
    }
    tools
}
