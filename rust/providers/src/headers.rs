//! Centralized protocol application headers matching `src/providers/shared/headers.ts`.

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::error::{ProviderError, ProviderErrorKind};

const ANTHROPIC_BETA_FEATURES: &str = "claude-code-20250219,context-1m-2025-08-07,interleaved-thinking-2025-05-14,context-management-2025-06-27,prompt-caching-scope-2026-01-05,mid-conversation-system-2026-04-07,advanced-tool-use-2025-11-20,effort-2025-11-24";

pub fn default_user_agent() -> String {
    format!("prism-vesicle/{} runtime/rust", env!("CARGO_PKG_VERSION"))
}

pub fn open_ai_chat_headers(user_agent: Option<&str>) -> Result<HeaderMap, ProviderError> {
    let mut map = HeaderMap::new();
    insert(&mut map, "accept", "*/*")?;
    insert(&mut map, "content-type", "application/json")?;
    insert_ua(&mut map, user_agent)?;
    Ok(map)
}

pub fn open_ai_responses_headers(
    stream: bool,
    user_agent: Option<&str>,
) -> Result<HeaderMap, ProviderError> {
    let mut map = HeaderMap::new();
    insert(
        &mut map,
        "accept",
        if stream {
            "text/event-stream"
        } else {
            "application/json"
        },
    )?;
    insert(&mut map, "content-type", "application/json")?;
    insert_ua(&mut map, user_agent)?;
    Ok(map)
}

pub fn anthropic_messages_headers(user_agent: Option<&str>) -> Result<HeaderMap, ProviderError> {
    let mut map = HeaderMap::new();
    insert(&mut map, "accept", "application/json")?;
    insert(&mut map, "anthropic-beta", ANTHROPIC_BETA_FEATURES)?;
    insert(
        &mut map,
        "anthropic-dangerous-direct-browser-access",
        "true",
    )?;
    insert(&mut map, "anthropic-version", "2023-06-01")?;
    insert(&mut map, "content-type", "application/json")?;
    insert_ua(&mut map, user_agent)?;
    insert(&mut map, "x-app", "cli")?;
    insert(&mut map, "x-stainless-arch", stainless_arch())?;
    insert(&mut map, "x-stainless-lang", "js")?;
    insert(&mut map, "x-stainless-os", stainless_os())?;
    insert(&mut map, "x-stainless-package-version", "0.94.0")?;
    insert(&mut map, "x-stainless-retry-count", "0")?;
    insert(&mut map, "x-stainless-runtime", "node")?;
    insert(&mut map, "x-stainless-runtime-version", "v22.0.0")?;
    insert(&mut map, "x-stainless-timeout", "600")?;
    Ok(map)
}

pub fn gemini_generate_content_headers(
    user_agent: Option<&str>,
) -> Result<HeaderMap, ProviderError> {
    let mut map = HeaderMap::new();
    insert(&mut map, "content-type", "application/json")?;
    insert_ua(&mut map, user_agent)?;
    insert(
        &mut map,
        "x-goog-api-client",
        "google-genai-sdk/1.30.0 gl-rust",
    )?;
    Ok(map)
}

pub fn insert_sensitive(
    map: &mut HeaderMap,
    name: &'static str,
    value: &str,
) -> Result<(), ProviderError> {
    let mut header_value = HeaderValue::from_str(value).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            format!("Invalid header value for {name}."),
        )
    })?;
    header_value.set_sensitive(true);
    map.insert(HeaderName::from_static(name), header_value);
    Ok(())
}

pub fn insert(map: &mut HeaderMap, name: &'static str, value: &str) -> Result<(), ProviderError> {
    let header_value = HeaderValue::from_str(value).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            format!("Invalid header value for {name}."),
        )
    })?;
    map.insert(HeaderName::from_static(name), header_value);
    Ok(())
}

fn insert_ua(map: &mut HeaderMap, user_agent: Option<&str>) -> Result<(), ProviderError> {
    match user_agent {
        Some(custom) => insert(map, "user-agent", custom),
        None => insert(map, "user-agent", &default_user_agent()),
    }
}

fn stainless_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

fn stainless_os() -> &'static str {
    match std::env::consts::OS {
        "windows" => "Windows",
        "macos" => "MacOS",
        "linux" => "Linux",
        other => other,
    }
}
