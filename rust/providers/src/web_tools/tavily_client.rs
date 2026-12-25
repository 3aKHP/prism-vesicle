//! Tavily HTTP client, credential resolution, bounded truncation, and error redaction
//! matching `src/core/tools/web/tavily-client.ts`.
//!
//! Per `docs/dev/PROVIDERS.md`, Tavily web tools do NOT use the provider transport
//! and do NOT inherit `VESICLE_PROVIDER_PROXY`.

use std::{
    collections::HashMap,
    env,
    time::{Duration, SystemTime},
};

use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{
    Client, Method, Response,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde_json::Value;
use vesicle_config::Dotenv;

use crate::{error::redact_secrets, types::CancelToken, web_tools::WebToolExecutionResult};

pub const TAVILY_API_KEY_ENV: &str = "TAVILY_API_KEY";
pub const DEFAULT_TAVILY_BASE_URL: &str = "https://api.tavily.com";
pub const DEFAULT_TAVILY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_TAVILY_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Resolve `TAVILY_API_KEY` from user-level `.env` (highest precedence) or process env.
/// Matches TS `effectiveEnv`: an explicit user-file entry shadows `process_env`
/// (even when blank), and a blank effective value is treated as absent.
pub fn load_tavily_api_key(
    user_file_env: Option<&HashMap<String, String>>,
    process_env: Option<&HashMap<String, String>>,
) -> Option<String> {
    if let Some(raw) = user_file_env.and_then(|map| map.get(TAVILY_API_KEY_ENV)) {
        let trimmed = raw.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(raw) = process_env.and_then(|map| map.get(TAVILY_API_KEY_ENV)) {
        let trimmed = raw.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    None
}

/// Resolve `TAVILY_API_KEY` from a loaded user-level [`Dotenv`] with process environment fallback.
/// An explicit user-file entry shadows process env even if empty, matching TS `effectiveEnv`.
pub fn load_tavily_api_key_from_dotenv(dotenv: &Dotenv) -> Option<String> {
    if let Some(raw) = dotenv.file_value(TAVILY_API_KEY_ENV) {
        let trimmed = raw.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    env::var(TAVILY_API_KEY_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Load `TAVILY_API_KEY` from the default user-level `.env` + current process environment.
pub fn load_tavily_api_key_from_host() -> Option<String> {
    if let Ok(dotenv) = Dotenv::load() {
        return load_tavily_api_key_from_dotenv(&dotenv);
    }
    env::var(TAVILY_API_KEY_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

pub(crate) fn build_tavily_client(
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<Client, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .no_proxy()
        .build()
        .map_err(|err| format!("Failed to build Tavily HTTP client: {err}"))
}

pub(crate) enum TavilyHttpError {
    Cancelled,
    Failed(String),
}

pub(crate) async fn send_tavily_request(
    client: &Client,
    method: Method,
    url: &str,
    api_key: &str,
    body: Option<&Value>,
    cancel: Option<&CancelToken>,
) -> Result<Response, TavilyHttpError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(TavilyHttpError::Cancelled);
    }
    let mut headers = HeaderMap::new();
    let mut auth = HeaderValue::from_str(&format!("Bearer {api_key}"))
        .map_err(|_| TavilyHttpError::Failed("Invalid Tavily API key header value.".into()))?;
    auth.set_sensitive(true);
    headers.insert(AUTHORIZATION, auth);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

    let mut req = client.request(method, url).headers(headers);
    if let Some(payload) = body {
        let serialized = serde_json::to_vec(payload).map_err(|err| {
            TavilyHttpError::Failed(format!("Failed to serialize Tavily request: {err}"))
        })?;
        req = req.body(serialized);
    }

    let send_res = match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err(TavilyHttpError::Cancelled),
                res = req.send() => res,
            }
        }
        None => req.send().await,
    };

    send_res.map_err(|err| {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return TavilyHttpError::Cancelled;
        }
        let detail = redact_secrets(&err.to_string(), &[api_key]);
        if err.is_timeout() {
            TavilyHttpError::Failed(format!("Tavily request timed out: {detail}"))
        } else {
            TavilyHttpError::Failed(format!("Tavily request failed: {detail}"))
        }
    })
}

pub(crate) async fn read_tavily_text(
    response: Response,
    api_key: &str,
    cancel: Option<&CancelToken>,
) -> Result<String, TavilyHttpError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(TavilyHttpError::Cancelled);
    }
    let res = match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => return Err(TavilyHttpError::Cancelled),
                text = response.text() => text,
            }
        }
        None => response.text().await,
    };
    res.map_err(|err| {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return TavilyHttpError::Cancelled;
        }
        TavilyHttpError::Failed(format!(
            "Failed to read Tavily response: {}",
            redact_secrets(&err.to_string(), &[api_key])
        ))
    })
}

pub(crate) async fn tavily_http_error(
    label: &str,
    response: Response,
    api_key: &str,
    cancel: Option<&CancelToken>,
) -> Result<String, TavilyHttpError> {
    let status = response.status();
    let reason = status.canonical_reason().unwrap_or("");
    let raw_body = match read_tavily_text(response, api_key, cancel).await {
        Ok(text) => text,
        Err(TavilyHttpError::Cancelled) => return Err(TavilyHttpError::Cancelled),
        Err(TavilyHttpError::Failed(_)) => String::new(),
    };
    let scrubbed = redact_secrets(&raw_body, &[api_key]);
    let status_part = if reason.is_empty() {
        format!("{}", status.as_u16())
    } else {
        format!("{} {}", status.as_u16(), reason)
    };
    if scrubbed.is_empty() {
        Ok(format!("Tavily {label} failed ({status_part})."))
    } else {
        Ok(format!(
            "Tavily {label} failed ({status_part}): {}",
            truncate_chars(&scrubbed, 500)
        ))
    }
}

pub(crate) fn tavily_missing(call_id: &str, name: &str, label: &str) -> WebToolExecutionResult {
    WebToolExecutionResult::failure(
        call_id,
        name,
        format!(
            "Tavily web {label} is not configured. Set TAVILY_API_KEY in the user-level prism-vesicle .env file or process environment."
        ),
    )
}

pub(crate) fn truncate_chars(value: &str, max: usize) -> String {
    let char_count = value.chars().count();
    if char_count <= max {
        return value.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    let mut out: String = value.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn now_iso_timestamp() -> String {
    DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn percent_encode_path_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}
