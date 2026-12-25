//! Structured provider errors, message sanitization, and secret redaction.

use std::fmt;

use serde::{Deserialize, Serialize};

const PROVIDER_MESSAGE_MAX_LENGTH: usize = 240;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    MissingCredentials,
    HttpError,
    NetworkError,
    StreamError,
    MalformedResponse,
    InvalidRequest,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureCategory {
    Credentials,
    Balance,
    NotFound,
    RateLimited,
    Server,
    Network,
    Stream,
    Malformed,
    Cancelled,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderFailureSummary {
    pub category: ProviderFailureCategory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    pub retryable: bool,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub message: String,
    pub provider_id: Option<String>,
    pub status: Option<u16>,
    pub retryable: bool,
    pub attempts: Option<u32>,
    pub code: Option<String>,
}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            provider_id: None,
            status: None,
            retryable: false,
            attempts: None,
            code: None,
        }
    }

    pub fn with_provider(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = Some(provider_id.into());
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn with_attempts(mut self, attempts: u32) -> Self {
        self.attempts = Some(attempts);
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    pub fn missing_credentials(provider_id: &str, label: Option<&str>) -> Self {
        let label = label.unwrap_or("provider API key");
        Self::new(
            ProviderErrorKind::MissingCredentials,
            format!("{label} is required before making a provider request."),
        )
        .with_provider(provider_id)
    }

    pub fn cancelled(provider_id: Option<&str>) -> Self {
        let mut error = Self::new(
            ProviderErrorKind::Cancelled,
            "The provider operation was cancelled.",
        );
        if let Some(id) = provider_id {
            error.provider_id = Some(id.to_owned());
        }
        error
    }

    pub fn summarize(&self) -> ProviderFailureSummary {
        let category = match self.kind {
            ProviderErrorKind::MissingCredentials => ProviderFailureCategory::Credentials,
            ProviderErrorKind::NetworkError => ProviderFailureCategory::Network,
            ProviderErrorKind::StreamError => ProviderFailureCategory::Stream,
            ProviderErrorKind::MalformedResponse => ProviderFailureCategory::Malformed,
            ProviderErrorKind::Cancelled => ProviderFailureCategory::Cancelled,
            ProviderErrorKind::InvalidRequest => ProviderFailureCategory::Unknown,
            ProviderErrorKind::HttpError => match self.status {
                Some(401 | 403) => ProviderFailureCategory::Credentials,
                Some(402) => ProviderFailureCategory::Balance,
                Some(404) => ProviderFailureCategory::NotFound,
                Some(408) => ProviderFailureCategory::Network,
                Some(429) => ProviderFailureCategory::RateLimited,
                Some(status) if status >= 500 => ProviderFailureCategory::Server,
                _ => ProviderFailureCategory::Unknown,
            },
        };
        let retryable = self.retryable
            || matches!(
                category,
                ProviderFailureCategory::Network
                    | ProviderFailureCategory::Server
                    | ProviderFailureCategory::RateLimited
                    | ProviderFailureCategory::Stream
            );
        ProviderFailureSummary {
            category,
            status: self.status,
            provider_id: self.provider_id.clone(),
            retryable,
            message: clean_provider_message(&self.message, PROVIDER_MESSAGE_MAX_LENGTH),
        }
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

/// Collapse control characters, Unicode BIDI/format characters, and whitespace to
/// a single bounded line so provider error text cannot corrupt terminal output.
pub fn clean_provider_message(raw: &str, max_length: usize) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        let code = ch as u32;
        if is_control_or_format(code) {
            continue;
        }
        if ch.is_whitespace() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(ch);
    }
    let char_count = cleaned.chars().count();
    if char_count <= max_length {
        return cleaned;
    }
    if max_length == 0 {
        return String::new();
    }
    let mut out: String = cleaned.chars().take(max_length - 1).collect();
    out.push('…');
    out
}

fn is_control_or_format(code: u32) -> bool {
    matches!(
        code,
        0x00..=0x08
            | 0x0B
            | 0x0C
            | 0x0E..=0x1F
            | 0x7F..=0x9F
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2066..=0x2069
            | 0xFEFF
    )
}

/// Scrub API keys, Bearer tokens, `x-api-key` / `x-goog-api-key` header values,
/// and URL `?key=` / `&key=` query parameters from error text and diagnostics.
pub fn redact_secrets(input: &str, secrets: &[&str]) -> String {
    let mut text = input.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, "[REDACTED]");
        }
    }
    text = redact_query_key(&text);
    text = redact_token_after_prefix(&text, "bearer ");
    text = redact_header_value(&text, "x-api-key");
    text = redact_header_value(&text, "x-goog-api-key");
    text
}

fn redact_query_key(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &input[i..];
        let matched = (bytes[i] == b'?' || bytes[i] == b'&')
            && bytes
                .get(i + 1..i + 5)
                .is_some_and(|slice| slice.eq_ignore_ascii_case(b"key="));
        if matched {
            out.push_str(&input[i..i + 5]);
            out.push_str("[REDACTED]");
            i += 5;
            while i < bytes.len() && !is_url_param_delimiter(bytes[i]) {
                i += 1;
            }
        } else {
            let ch = rest.chars().next().expect("non-empty slice");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_token_after_prefix(input: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let pbytes = prefix.as_bytes();
    let plen = pbytes.len();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &input[i..];
        let matched = bytes
            .get(i..i + plen)
            .is_some_and(|slice| slice.eq_ignore_ascii_case(pbytes))
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        if matched {
            out.push_str(&input[i..i + plen]);
            i += plen;
            while i < bytes.len() && bytes[i] == b' ' {
                out.push(' ');
                i += 1;
            }
            let start = i;
            while i < bytes.len() && !is_token_delimiter(bytes[i]) {
                i += 1;
            }
            if i > start {
                out.push_str("[REDACTED]");
            }
        } else {
            let ch = rest.chars().next().expect("non-empty slice");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_header_value(input: &str, header: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let hbytes = header.as_bytes();
    let hlen = hbytes.len();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &input[i..];
        let matched = bytes
            .get(i..i + hlen)
            .is_some_and(|slice| slice.eq_ignore_ascii_case(hbytes))
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && bytes
                .get(i + hlen)
                .is_some_and(|delim| matches!(delim, b':' | b'='));
        if matched {
            out.push_str(&input[i..=i + hlen]);
            i += hlen + 1;
            while i < bytes.len() && bytes[i] == b' ' {
                out.push(' ');
                i += 1;
            }
            let start = i;
            while i < bytes.len() && !is_token_delimiter(bytes[i]) {
                i += 1;
            }
            if i > start {
                out.push_str("[REDACTED]");
            }
        } else {
            let ch = rest.chars().next().expect("non-empty slice");
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_url_param_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(byte, b'&' | b'#' | b'"' | b'\'' | b')' | b']' | b'>' | b',')
}

fn is_token_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(byte, b'"' | b'\'' | b',' | b';' | b')' | b']' | b'>' | b'}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_api_keys_bearer_headers_and_gemini_query_param() {
        let raw = "GET https://generativelanguage.googleapis.com/v1beta/models?key=AIzaSecret123&alt=sse failed; Authorization: Bearer sk-live-9999 x-api-key: ant-secret-777";
        let scrubbed = redact_secrets(raw, &["my-extra-key"]);
        assert!(!scrubbed.contains("AIzaSecret123"));
        assert!(!scrubbed.contains("sk-live-9999"));
        assert!(!scrubbed.contains("ant-secret-777"));
        assert!(scrubbed.contains("?key=[REDACTED]&alt=sse"));
        assert!(scrubbed.contains("Bearer [REDACTED]"));
        assert!(scrubbed.contains("x-api-key: [REDACTED]"));
    }

    #[test]
    fn redacts_utf8_error_prose_containing_question_and_ampersand_without_panicking() {
        let raw = "错误?你好世界 &中文错误 ?key=AIzaUtf8Secret&next=你好";
        let scrubbed = redact_secrets(raw, &[]);
        assert!(!scrubbed.contains("AIzaUtf8Secret"));
        assert!(scrubbed.contains("错误?你好世界 &中文错误 ?key=[REDACTED]&next=你好"));
    }

    #[test]
    fn clean_provider_message_strips_bidi_and_truncates_on_scalar_boundary() {
        let raw = "a\u{200b}b\u{202e}c\u{feff} \n\t d\u{0085}e";
        assert_eq!(clean_provider_message(raw, 240), "abc de");

        let emojis = "😀😀😀😀😀";
        assert_eq!(clean_provider_message(emojis, 3), "😀😀…");
    }
}
