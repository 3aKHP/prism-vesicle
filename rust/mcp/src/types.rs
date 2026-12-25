use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

pub const SUPPORTED_MODERN_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28"];
pub const DEFAULT_LEGACY_PROTOCOL_VERSION: &str = "2025-03-26";
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 30.0;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum McpTransport {
    #[default]
    #[serde(rename = "streamable-http")]
    StreamableHttp,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpProtocolEra {
    Legacy,
    Modern,
    Unknown,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum McpNegotiationMode {
    #[default]
    Legacy,
    Modern,
    Auto,
}

impl McpNegotiationMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "legacy" => Some(Self::Legacy),
            "modern" => Some(Self::Modern),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpFailureKind {
    Config,
    Probe,
    Auth,
    Timeout,
    Transport,
    LegacyHandshake,
    StaleSession,
    ModernNegotiation,
    Routing,
    UnsupportedCapability,
    Protocol,
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpServerConfig {
    pub id: String,
    pub enabled: bool,
    pub transport: McpTransport,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub timeout_seconds: f64,
    pub protocol_version: String,
    pub negotiation: McpNegotiationMode,
    pub supported_protocol_versions: Vec<String>,
    pub tool_prefix: Option<String>,
    pub include_tools: Vec<String>,
    pub exclude_tools: Vec<String>,
    pub enabled_engines: Vec<String>,
}

impl McpServerConfig {
    pub fn minimal(id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            enabled: true,
            transport: McpTransport::StreamableHttp,
            url: url.into(),
            headers: BTreeMap::new(),
            timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
            protocol_version: DEFAULT_LEGACY_PROTOCOL_VERSION.to_owned(),
            negotiation: McpNegotiationMode::Legacy,
            supported_protocol_versions: SUPPORTED_MODERN_PROTOCOL_VERSIONS
                .iter()
                .map(|v| (*v).to_owned())
                .collect(),
            tool_prefix: None,
            include_tools: Vec::new(),
            exclude_tools: Vec::new(),
            enabled_engines: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpConfig {
    pub enabled: bool,
    pub path: String,
    pub servers: Vec<McpServerConfig>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct McpRawTool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "inputSchema", skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    #[serde(rename = "input_schema", skip_serializing_if = "Option::is_none")]
    pub input_schema_snake: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolBinding {
    pub alias: String,
    pub server_id: String,
    pub tool_name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct McpToolFunction {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct McpToolDefinition {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: McpToolFunction,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct McpToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolEvent {
    pub kind: String,
    pub server_id: String,
    pub alias: String,
    pub tool_name: String,
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted_content_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_structured_content: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolResult {
    pub call_id: String,
    pub name: String,
    pub ok: bool,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_event: Option<McpToolEvent>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStatus {
    pub id: String,
    pub transport: McpTransport,
    pub enabled: bool,
    pub connected: bool,
    pub tool_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub negotiation: Option<McpNegotiationMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub era: Option<McpProtocolEra>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<McpFailureKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInlineImageCandidate {
    pub content_index: usize,
    pub data: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum McpDeferredContentCandidate {
    Audio {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    Resource {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        scheme: Option<String>,
        #[serde(rename = "hasText")]
        has_text: bool,
        #[serde(rename = "hasBlob")]
        has_blob: bool,
    },
    Link {
        #[serde(rename = "contentIndex")]
        content_index: usize,
        #[serde(rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        scheme: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpResultDiagnosticCode {
    InvalidResponse,
    InvalidContentItem,
    InvalidImage,
    UnknownContentType,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResultDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_index: Option<usize>,
    pub code: McpResultDiagnosticCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolCallResult {
    pub text: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    pub images: Vec<McpInlineImageCandidate>,
    pub deferred: Vec<McpDeferredContentCandidate>,
    pub diagnostics: Vec<McpResultDiagnostic>,
    pub is_error: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpError {
    pub failure_kind: Option<McpFailureKind>,
    pub cancelled: bool,
    pub message: String,
}

impl McpError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            failure_kind: None,
            cancelled: false,
            message: message.into(),
        }
    }

    pub fn classified(kind: McpFailureKind, message: impl Into<String>) -> Self {
        Self {
            failure_kind: Some(kind),
            cancelled: false,
            message: message.into(),
        }
    }

    pub fn cancelled() -> Self {
        Self {
            failure_kind: None,
            cancelled: true,
            message: "The operation was aborted.".to_owned(),
        }
    }
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for McpError {}

/// Cooperative cancellation signal for MCP connect, list, call, and delivery.
#[derive(Clone, Debug)]
pub struct McpCancellation {
    tx: watch::Sender<bool>,
    rx: watch::Receiver<bool>,
}

impl Default for McpCancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl McpCancellation {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self { tx, rx }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }
}

pub fn sanitize_tool_name(value: &str) -> String {
    let trimmed = value.trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_underscore = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    let normalized = out.trim_matches('_');
    if normalized.is_empty() {
        "tool".to_owned()
    } else {
        normalized.to_owned()
    }
}

pub fn build_mcp_tool_alias(server_id: &str, tool_name: &str, prefix: Option<&str>) -> String {
    let base_prefix = sanitize_tool_name(prefix.filter(|p| !p.is_empty()).unwrap_or(server_id));
    let base_tool = sanitize_tool_name(tool_name);
    let alias = format!("mcp_{base_prefix}_{base_tool}");
    if alias.len() <= 64 {
        return alias;
    }
    let input = format!("{server_id}:{tool_name}");
    let digest = &sha1_hex(input.as_bytes())[..8];
    let suffix = format!("_{digest}");
    format!("{}{suffix}", &alias[..64 - suffix.len()])
}

pub fn schema_from_mcp_tool(raw_tool: &McpRawTool) -> Value {
    for candidate in [&raw_tool.input_schema, &raw_tool.input_schema_snake] {
        if let Some(Value::Object(obj)) = candidate {
            return Value::Object(obj.clone());
        }
    }
    json!({ "type": "object", "properties": {} })
}

pub fn tool_definition_from_mcp_binding(binding: &McpToolBinding) -> McpToolDefinition {
    McpToolDefinition {
        kind: "function".to_owned(),
        function: McpToolFunction {
            name: binding.alias.clone(),
            description: format!("[MCP/{}] {}", binding.server_id, binding.description),
            parameters: binding.input_schema.clone(),
        },
    }
}

pub fn mcp_tool_filter_matches(filters: &HashSet<String>, binding: &McpToolBinding) -> bool {
    filters.contains(&binding.tool_name) || filters.contains(&binding.alias)
}

/// Normalize a `tools/call` result, rejecting modern `input_required` (MRTR)
/// and `task` results fail-closed as invalid tool results.
pub fn normalize_tool_call_result(payload: &Value) -> McpToolCallResult {
    if let Some(obj) = payload.as_object()
        && matches!(
            obj.get("resultType").and_then(Value::as_str),
            Some("input_required" | "task")
        )
    {
        return McpToolCallResult {
            text: Vec::new(),
            structured_content: None,
            images: Vec::new(),
            deferred: Vec::new(),
            diagnostics: vec![McpResultDiagnostic {
                content_index: None,
                code: McpResultDiagnosticCode::InvalidResponse,
                declared_type: None,
            }],
            is_error: true,
        };
    }
    normalize_mcp_tool_result(payload)
}

pub fn normalize_mcp_tool_result(payload: &Value) -> McpToolCallResult {
    let Some(obj) = payload.as_object() else {
        return McpToolCallResult {
            text: Vec::new(),
            structured_content: None,
            images: Vec::new(),
            deferred: Vec::new(),
            diagnostics: vec![McpResultDiagnostic {
                content_index: None,
                code: McpResultDiagnosticCode::InvalidResponse,
                declared_type: None,
            }],
            is_error: true,
        };
    };

    let mut text = Vec::new();
    let mut images = Vec::new();
    let mut deferred = Vec::new();
    let mut diagnostics = Vec::new();

    if let Some(content) = obj.get("content") {
        if let Some(items) = content.as_array() {
            for (content_index, item) in items.iter().enumerate() {
                let Some(record) = item.as_object() else {
                    diagnostics.push(McpResultDiagnostic {
                        content_index: Some(content_index),
                        code: McpResultDiagnosticCode::InvalidContentItem,
                        declared_type: None,
                    });
                    continue;
                };
                match record.get("type").and_then(Value::as_str) {
                    Some("text") if record.get("text").is_some_and(Value::is_string) => {
                        let normalized = record["text"].as_str().unwrap_or_default().trim();
                        if !normalized.is_empty() {
                            text.push(normalized.to_owned());
                        }
                    }
                    Some("image") => {
                        let data = record
                            .get("data")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty());
                        let mime_type = record
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let (Some(data), Some(mime_type)) = (data, mime_type) {
                            images.push(McpInlineImageCandidate {
                                content_index,
                                data: data.to_owned(),
                                mime_type: mime_type.to_owned(),
                            });
                        } else {
                            diagnostics.push(McpResultDiagnostic {
                                content_index: Some(content_index),
                                code: McpResultDiagnosticCode::InvalidImage,
                                declared_type: Some("image".to_owned()),
                            });
                        }
                    }
                    Some("audio") => {
                        deferred.push(McpDeferredContentCandidate::Audio {
                            content_index,
                            mime_type: optional_mime_type(record),
                        });
                    }
                    Some("resource") => {
                        let Some(resource) = record.get("resource").and_then(Value::as_object)
                        else {
                            diagnostics.push(McpResultDiagnostic {
                                content_index: Some(content_index),
                                code: McpResultDiagnosticCode::InvalidContentItem,
                                declared_type: Some("resource".to_owned()),
                            });
                            continue;
                        };
                        deferred.push(McpDeferredContentCandidate::Resource {
                            content_index,
                            mime_type: optional_mime_type(resource),
                            scheme: reference_scheme(resource.get("uri")),
                            has_text: resource.get("text").is_some_and(Value::is_string),
                            has_blob: resource.get("blob").is_some_and(Value::is_string),
                        });
                    }
                    Some("resource_link" | "url" | "link") => {
                        deferred.push(McpDeferredContentCandidate::Link {
                            content_index,
                            mime_type: optional_mime_type(record),
                            scheme: reference_scheme(
                                record
                                    .get("uri")
                                    .filter(|v| !v.is_null())
                                    .or_else(|| record.get("url")),
                            ),
                        });
                    }
                    _ => {
                        diagnostics.push(McpResultDiagnostic {
                            content_index: Some(content_index),
                            code: McpResultDiagnosticCode::UnknownContentType,
                            declared_type: declared_content_type(record.get("type")),
                        });
                    }
                }
            }
        } else {
            diagnostics.push(McpResultDiagnostic {
                content_index: None,
                code: McpResultDiagnosticCode::InvalidResponse,
                declared_type: None,
            });
        }
    }

    McpToolCallResult {
        text,
        structured_content: obj.get("structuredContent").cloned(),
        images,
        deferred,
        diagnostics,
        is_error: obj.get("isError") == Some(&Value::Bool(true)),
    }
}

fn optional_mime_type(record: &Map<String, Value>) -> Option<String> {
    record
        .get("mimeType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(128).collect())
}

fn reference_scheme(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?.trim();
    let colon = raw.find(':')?;
    let scheme = &raw[..colon];
    let mut bytes = scheme.bytes();
    let first = bytes.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-')) {
        return None;
    }
    Some(scheme.to_ascii_lowercase().chars().take(32).collect())
}

fn declared_content_type(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let cleaned: String = raw
        .chars()
        .filter(|ch| !matches!(*ch as u32, 0x00..=0x1f | 0x7f))
        .take(64)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Redact URLs, bearer tokens, and secret header values from error diagnostics
/// before surfacing them in status reports or tool results.
pub fn redact_message(raw: &str) -> String {
    let step1 = redact_urls(raw);
    let step2 = redact_bearer(&step1);
    let step3 = redact_secret_kv(&step2);
    step3.chars().take(256).collect()
}

fn redact_urls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let mut idx = 0;
    while idx < input.len() {
        let rest_lower = &lower[idx..];
        let next_http = rest_lower.find("http://");
        let next_https = rest_lower.find("https://");
        let rel = match (next_http, next_https) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => {
                out.push_str(&input[idx..]);
                break;
            }
        };
        out.push_str(&input[idx..idx + rel]);
        let start = idx + rel;
        let end = input[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
            .map_or(input.len(), |offset| start + offset);
        out.push_str("[redacted URL]");
        idx = end;
    }
    out
}

fn redact_bearer(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let mut idx = 0;
    while idx < input.len() {
        let Some(rel) = lower[idx..].find("bearer") else {
            out.push_str(&input[idx..]);
            break;
        };
        let start = idx + rel;
        let after = start + "bearer".len();
        let ws_len = input[after..]
            .bytes()
            .take_while(|b| b.is_ascii_whitespace())
            .count();
        if ws_len == 0 || after + ws_len >= input.len() {
            out.push_str(&input[idx..after]);
            idx = after;
            continue;
        }
        out.push_str(&input[idx..start]);
        out.push_str("Bearer [redacted]");
        let token_start = after + ws_len;
        let token_end = input[token_start..]
            .find(char::is_whitespace)
            .map_or(input.len(), |offset| token_start + offset);
        idx = token_end;
    }
    out
}

fn redact_secret_kv(input: &str) -> String {
    const KEYS: &[&str] = &[
        "authorization",
        "x-api-key",
        "x-auth-token",
        "cookie",
        "apikey",
        "api_key",
    ];
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    let mut idx = 0;
    while idx < input.len() {
        let found = KEYS
            .iter()
            .filter_map(|key| lower[idx..].find(key).map(|rel| (rel, key.len())))
            .min_by_key(|&(rel, _)| rel);
        let Some((rel, key_len)) = found else {
            out.push_str(&input[idx..]);
            break;
        };
        let key_start = idx + rel;
        let key_end = key_start + key_len;
        let tail = &input[key_end..];
        let trimmed_ws = tail.len() - tail.trim_start_matches([' ', '\t']).len();
        let after_ws = &tail[trimmed_ws..];
        let Some(sep) = after_ws.bytes().next().filter(|b| matches!(b, b':' | b'=')) else {
            out.push_str(&input[idx..key_end]);
            idx = key_end;
            continue;
        };
        let _ = sep;
        let after_sep = &after_ws[1..];
        let val_ws = after_sep.len() - after_sep.trim_start_matches([' ', '\t']).len();
        let val_start = key_end + trimmed_ws + 1 + val_ws;
        if val_start >= input.len() {
            out.push_str(&input[idx..val_start]);
            idx = val_start;
            continue;
        }
        let val_end = input[val_start..]
            .find(|c: char| c.is_whitespace() || matches!(c, ';' | ',' | '$'))
            .map_or(input.len(), |offset| val_start + offset);
        if val_end == val_start {
            out.push_str(&input[idx..val_start]);
            idx = val_start;
            continue;
        }
        out.push_str(&input[idx..key_end]);
        out.push_str(": [redacted]");
        idx = val_end;
    }
    out
}

/// Pure safe RFC 3174 SHA-1 used strictly for non-cryptographic tool alias
/// truncation parity with TypeScript's `buildMcpToolAlias`.
fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xefcd_ab89;
    let mut h2: u32 = 0x98ba_dcfe;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xc3d2_e1f0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a82_7999),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_rfc3174_vector_and_alias_truncation_matches_ts() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            build_mcp_tool_alias("prts wiki", "search/prts", Some("prts")),
            "mcp_prts_search_prts"
        );
        let long_tool = "x".repeat(100);
        let alias = build_mcp_tool_alias("server", &long_tool, Some("very-long-prefix"));
        assert_eq!(alias.len(), 64);
        let expected_digest = &sha1_hex(format!("server:{long_tool}").as_bytes())[..8];
        assert!(alias.ends_with(&format!("_{expected_digest}")));
    }

    #[test]
    fn redact_message_strips_urls_bearer_and_secret_headers() {
        let msg = "failed calling https://secret.example.test/path?k=1 with Bearer tok123 and X-API-Key: supersecret";
        let redacted = redact_message(msg);
        assert!(!redacted.contains("secret.example.test"));
        assert!(!redacted.contains("tok123"));
        assert!(!redacted.contains("supersecret"));
        assert!(redacted.contains("[redacted URL]"));
        assert!(redacted.contains("Bearer [redacted]"));
        assert!(redacted.contains("X-API-Key: [redacted]"));
    }
}
