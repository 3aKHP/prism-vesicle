//! Endpoint fingerprint and canonical owner keys matching `src/providers/openai-responses/owner.ts`.

use sha2::{Digest, Sha256};
use url::Url;

use crate::error::{ProviderError, ProviderErrorKind};

pub const OPEN_AI_RESPONSES_PROTOCOL: &str = "openai-responses";

/// SHA-256 fingerprint of the normalized base URL (`sha256:<hex>`), matching
/// `new URL(baseUrl).toString().replace(/\/$/, "")`.
pub fn responses_endpoint_fingerprint(base_url: &str) -> Result<String, ProviderError> {
    let parsed = Url::parse(base_url).map_err(|_| {
        ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "OpenAI Responses base URL must be a valid URL.",
        )
    })?;
    let raw = parsed.as_str();
    let normalized = raw.strip_suffix('/').unwrap_or(raw);
    let digest = Sha256::digest(normalized.as_bytes());
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Canonical owner key for per-owner module state (WebSocket session registry
/// and negotiated compaction variant).
pub fn responses_owner_key(
    provider_id: &str,
    model: &str,
    endpoint_fingerprint: &str,
    profile: &str,
) -> String {
    format!("{provider_id}\0{model}\0{endpoint_fingerprint}\0{profile}")
}
