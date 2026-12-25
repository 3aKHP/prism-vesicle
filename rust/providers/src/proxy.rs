//! Provider proxy policy, resolver, redaction, and diagnostics matching
//! `src/providers/shared/proxy.ts`.
//!
//! Runtime-only policy shared across provider HTTP(S) and WebSocket transports.
//! Proxy URLs, hosts, ports, credentials, bypass entries, and fingerprints never
//! enter `ProviderRequest`, provider state envelopes, session JSONL, or logs.

use std::{collections::HashMap, env, fmt, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;
use vesicle_config::Dotenv;

use crate::error::{ProviderError, ProviderErrorKind};

/// Canonical Vesicle proxy setting in the user-level `.env` beside `providers.yaml`.
pub const PROVIDER_PROXY_ENV_KEY: &str = "VESICLE_PROVIDER_PROXY";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxySource {
    UserFile,
    ProcessVesicle,
    ProcessStandard,
    None,
}

impl ProxySource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserFile => "user-file",
            Self::ProcessVesicle => "process-vesicle",
            Self::ProcessStandard => "process-standard",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExplicitProxySource {
    UserFile,
    ProcessVesicle,
}

impl From<ExplicitProxySource> for ProxySource {
    fn from(source: ExplicitProxySource) -> Self {
        match source {
            ExplicitProxySource::UserFile => Self::UserFile,
            ExplicitProxySource::ProcessVesicle => Self::ProcessVesicle,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum StandardProxyVariable {
    #[serde(rename = "https_proxy")]
    HttpsProxyLower,
    #[serde(rename = "HTTPS_PROXY")]
    HttpsProxyUpper,
    #[serde(rename = "http_proxy")]
    HttpProxyLower,
    #[serde(rename = "HTTP_PROXY")]
    HttpProxyUpper,
}

impl StandardProxyVariable {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HttpsProxyLower => "https_proxy",
            Self::HttpsProxyUpper => "HTTPS_PROXY",
            Self::HttpProxyLower => "http_proxy",
            Self::HttpProxyUpper => "HTTP_PROXY",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyScheme {
    Http,
    Https,
}

impl ProxyScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyAuth {
    None,
    Basic,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DirectReason {
    None,
    NoProxy,
}

impl DirectReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::NoProxy => "no-proxy",
        }
    }
}

/// Validated, non-revealing proxy URL. The normalized URL (including optional
/// Basic credentials) is private and escapes only at the exact transport call
/// site via [`SecretProxyUrl::as_transport_url`].
#[derive(Clone, Eq, PartialEq)]
pub struct SecretProxyUrl {
    normalized: String,
    scheme: ProxyScheme,
    auth_configured: bool,
}

impl SecretProxyUrl {
    pub const fn scheme(&self) -> ProxyScheme {
        self.scheme
    }

    pub const fn auth_configured(&self) -> bool {
        self.auth_configured
    }

    /// Transport-only accessor for HTTP/WebSocket proxy clients. Never log or serialize.
    pub fn as_transport_url(&self) -> &str {
        &self.normalized
    }
}

impl fmt::Debug for SecretProxyUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretProxyUrl")
            .field("scheme", &self.scheme)
            .field("auth_configured", &self.auth_configured)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StandardProxyCandidate {
    pub secret_url: SecretProxyUrl,
    pub variable: StandardProxyVariable,
}

#[derive(Clone, Eq, PartialEq)]
pub enum ProviderProxyPolicy {
    Explicit {
        secret_url: SecretProxyUrl,
        source: ExplicitProxySource,
    },
    Environment {
        secure: Option<StandardProxyCandidate>,
        plain: Option<StandardProxyCandidate>,
        no_proxy: Option<String>,
    },
    Direct,
}

impl fmt::Debug for ProviderProxyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Explicit { secret_url, source } => f
                .debug_struct("Explicit")
                .field("secret_url", secret_url)
                .field("source", source)
                .finish(),
            Self::Environment {
                secure,
                plain,
                no_proxy,
            } => f
                .debug_struct("Environment")
                .field("secure", secure)
                .field("plain", plain)
                .field("no_proxy_set", &no_proxy.is_some())
                .finish(),
            Self::Direct => f.write_str("Direct"),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProviderProxyRoute {
    Direct {
        reason: DirectReason,
    },
    Proxy {
        secret_url: SecretProxyUrl,
        source: ProxySource,
        auth: ProxyAuth,
    },
}

impl ProviderProxyRoute {
    pub const fn is_proxy(&self) -> bool {
        matches!(self, Self::Proxy { .. })
    }

    pub fn secret_url(&self) -> Option<&SecretProxyUrl> {
        match self {
            Self::Proxy { secret_url, .. } => Some(secret_url),
            Self::Direct { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyDiagnosticRoute {
    Direct,
    ProxyConfigured,
    Bypassed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderProxyDiagnostic {
    pub route: ProxyDiagnosticRoute,
    pub source: ProxySource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<ProxyScheme>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_configured: Option<bool>,
}

/// Validate a Vesicle proxy URL. Accepted: absolute `http:`/`https:` URL with a
/// non-empty host, empty-or-`/` path, no query or fragment, optional URL userinfo.
/// Never echoes the raw value or credentials in any error.
pub fn validate_proxy_url(raw: &str) -> Result<SecretProxyUrl, ProviderError> {
    let mut parsed = Url::parse(raw).map_err(|_| invalid_proxy_config())?;
    let scheme = match parsed.scheme() {
        "http" => ProxyScheme::Http,
        "https" => ProxyScheme::Https,
        _ => {
            return Err(ProviderError::new(
                ProviderErrorKind::NetworkError,
                "Provider proxy URL must use http or https.",
            )
            .with_code("unsupported_proxy_scheme")
            .with_retryable(false));
        }
    };
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(invalid_proxy_config());
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(invalid_proxy_config());
    }
    if parsed.query().is_some_and(|q| !q.is_empty())
        || parsed.fragment().is_some_and(|f| !f.is_empty())
    {
        return Err(invalid_proxy_config());
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    let auth_configured =
        !parsed.username().is_empty() || parsed.password().is_some_and(|p| !p.is_empty());
    Ok(SecretProxyUrl {
        normalized: parsed.to_string(),
        scheme,
        auth_configured,
    })
}

fn invalid_proxy_config() -> ProviderError {
    ProviderError::new(
        ProviderErrorKind::NetworkError,
        "Provider proxy URL is invalid. Set VESICLE_PROVIDER_PROXY to a complete http:// or https:// URL.",
    )
    .with_code("invalid_proxy_config")
    .with_retryable(false)
}

fn non_blank(value: Option<&str>) -> Option<&str> {
    let trimmed = value?.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Resolve proxy policy from separate user-level `.env` and process environment maps.
/// Precedence: user-file `VESICLE_PROVIDER_PROXY` → process `VESICLE_PROVIDER_PROXY`
/// → inherited `https_proxy`/`HTTPS_PROXY`/`http_proxy`/`HTTP_PROXY` → direct.
/// Blank values fall through. Standard proxy vars are read only from `process_env`.
pub fn load_provider_proxy_policy(
    user_file_env: &HashMap<String, String>,
    process_env: &HashMap<String, String>,
) -> Result<ProviderProxyPolicy, ProviderError> {
    if let Some(raw) = non_blank(
        user_file_env
            .get(PROVIDER_PROXY_ENV_KEY)
            .map(String::as_str),
    ) {
        return Ok(ProviderProxyPolicy::Explicit {
            secret_url: validate_proxy_url(raw)?,
            source: ExplicitProxySource::UserFile,
        });
    }
    if let Some(raw) = non_blank(process_env.get(PROVIDER_PROXY_ENV_KEY).map(String::as_str)) {
        return Ok(ProviderProxyPolicy::Explicit {
            secret_url: validate_proxy_url(raw)?,
            source: ExplicitProxySource::ProcessVesicle,
        });
    }
    let secure = select_standard_candidate(true, process_env);
    let plain = select_standard_candidate(false, process_env);
    if secure.is_none() && plain.is_none() {
        return Ok(ProviderProxyPolicy::Direct);
    }
    let no_proxy = non_blank(process_env.get("NO_PROXY").map(String::as_str))
        .or_else(|| non_blank(process_env.get("no_proxy").map(String::as_str)))
        .map(str::to_owned);
    Ok(ProviderProxyPolicy::Environment {
        secure,
        plain,
        no_proxy,
    })
}

/// Resolve proxy policy from a loaded user-level [`Dotenv`] and the current process environment.
pub fn load_provider_proxy_policy_from_dotenv(
    dotenv: &Dotenv,
) -> Result<ProviderProxyPolicy, ProviderError> {
    let mut user_file_env = HashMap::new();
    if let Some(value) = dotenv.file_value(PROVIDER_PROXY_ENV_KEY) {
        user_file_env.insert(PROVIDER_PROXY_ENV_KEY.to_owned(), value.to_owned());
    }
    // Look up each known key via `env::var` so Windows case-insensitive lookups
    // resolve properly while POSIX keeps exact lowercase > uppercase precedence.
    let mut process_env = HashMap::new();
    for key in [
        PROVIDER_PROXY_ENV_KEY,
        "https_proxy",
        "HTTPS_PROXY",
        "http_proxy",
        "HTTP_PROXY",
        "NO_PROXY",
        "no_proxy",
    ] {
        if let Ok(value) = env::var(key) {
            process_env.insert(key.to_owned(), value);
        }
    }
    load_provider_proxy_policy(&user_file_env, &process_env)
}

fn select_standard_candidate(
    secure: bool,
    process_env: &HashMap<String, String>,
) -> Option<StandardProxyCandidate> {
    let vars = if secure {
        [
            StandardProxyVariable::HttpsProxyLower,
            StandardProxyVariable::HttpsProxyUpper,
        ]
    } else {
        [
            StandardProxyVariable::HttpProxyLower,
            StandardProxyVariable::HttpProxyUpper,
        ]
    };
    for variable in vars {
        let Some(raw) = non_blank(process_env.get(variable.as_str()).map(String::as_str)) else {
            continue;
        };
        if let Ok(secret_url) = validate_proxy_url(raw) {
            return Some(StandardProxyCandidate {
                secret_url,
                variable,
            });
        }
    }
    None
}

/// `NO_PROXY` matching matching the TS/Bun parity contract:
/// `*` matches all; comma-separated entries with surrounding whitespace ignored;
/// exact hostname (case-insensitive); leading-dot domain suffix (also matching
/// the bare suffix host); IPv4/IPv6 literals. Port-restricted entries (`host:port`)
/// and `*.` wildcards are intentionally not matched.
pub fn matches_no_proxy(no_proxy: &str, host: &str) -> bool {
    let target = strip_ipv6_brackets(host).to_ascii_lowercase();
    for raw_entry in no_proxy.split(',') {
        let entry = raw_entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        if let Some(suffix) = entry.strip_prefix('.') {
            if !suffix.is_empty() && (target == suffix || target.ends_with(&entry)) {
                return true;
            }
            continue;
        }
        if entry == target || strip_ipv6_brackets(&entry) == target {
            return true;
        }
    }
    false
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Resolve the effective proxy route for any HTTP(S) or WS(S) destination URL.
/// Both HTTP and WebSocket transports share this exact resolver so they always
/// pick the same route for a given destination.
pub fn resolve_proxy_route(destination: &Url, policy: &ProviderProxyPolicy) -> ProviderProxyRoute {
    match policy {
        ProviderProxyPolicy::Explicit { secret_url, source } => ProviderProxyRoute::Proxy {
            secret_url: secret_url.clone(),
            source: (*source).into(),
            auth: if secret_url.auth_configured() {
                ProxyAuth::Basic
            } else {
                ProxyAuth::None
            },
        },
        ProviderProxyPolicy::Direct => ProviderProxyRoute::Direct {
            reason: DirectReason::None,
        },
        ProviderProxyPolicy::Environment {
            secure,
            plain,
            no_proxy,
        } => {
            let is_secure = matches!(destination.scheme(), "https" | "wss");
            let candidate = if is_secure {
                secure.as_ref()
            } else {
                plain.as_ref()
            };
            let Some(candidate) = candidate else {
                return ProviderProxyRoute::Direct {
                    reason: DirectReason::None,
                };
            };
            if let Some(no_proxy) = no_proxy.as_deref()
                && let Some(host) = destination.host_str()
                && matches_no_proxy(no_proxy, host)
            {
                return ProviderProxyRoute::Direct {
                    reason: DirectReason::NoProxy,
                };
            }
            ProviderProxyRoute::Proxy {
                secret_url: candidate.secret_url.clone(),
                source: ProxySource::ProcessStandard,
                auth: if candidate.secret_url.auth_configured() {
                    ProxyAuth::Basic
                } else {
                    ProxyAuth::None
                },
            }
        }
    }
}

/// Alias for [`resolve_proxy_route`] for HTTP(S) destinations.
pub fn resolve_http_route(destination: &Url, policy: &ProviderProxyPolicy) -> ProviderProxyRoute {
    resolve_proxy_route(destination, policy)
}

/// Alias for [`resolve_proxy_route`] for WS(S) destinations.
pub fn resolve_websocket_route(
    destination: &Url,
    policy: &ProviderProxyPolicy,
) -> ProviderProxyRoute {
    resolve_proxy_route(destination, policy)
}

/// In-memory route fingerprint (`sha256:<hex>`) for WebSocket socket ownership only.
/// Never reveals proxy host, port, URL, or credentials.
pub fn proxy_route_fingerprint(route: &ProviderProxyRoute) -> String {
    let payload = match route {
        ProviderProxyRoute::Direct { reason } => format!("v1:direct:{}", reason.as_str()),
        ProviderProxyRoute::Proxy {
            secret_url, source, ..
        } => format!(
            "v1:proxy:{}:{}",
            source.as_str(),
            secret_url.as_transport_url()
        ),
    };
    let digest = Sha256::digest(payload.as_bytes());
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Bounded, non-revealing diagnostic view for the selected destination.
pub fn describe_provider_proxy(
    policy: &ProviderProxyPolicy,
    destination: &Url,
) -> ProviderProxyDiagnostic {
    match policy {
        ProviderProxyPolicy::Explicit { secret_url, source } => ProviderProxyDiagnostic {
            route: ProxyDiagnosticRoute::ProxyConfigured,
            source: (*source).into(),
            variable: Some(PROVIDER_PROXY_ENV_KEY.to_owned()),
            scheme: Some(secret_url.scheme()),
            auth_configured: Some(secret_url.auth_configured()),
        },
        ProviderProxyPolicy::Direct => ProviderProxyDiagnostic {
            route: ProxyDiagnosticRoute::Direct,
            source: ProxySource::None,
            variable: None,
            scheme: None,
            auth_configured: None,
        },
        ProviderProxyPolicy::Environment {
            secure,
            plain,
            no_proxy,
        } => {
            let is_secure = matches!(destination.scheme(), "https" | "wss");
            let candidate = if is_secure {
                secure.as_ref()
            } else {
                plain.as_ref()
            };
            let Some(candidate) = candidate else {
                return ProviderProxyDiagnostic {
                    route: ProxyDiagnosticRoute::Direct,
                    source: ProxySource::None,
                    variable: None,
                    scheme: None,
                    auth_configured: None,
                };
            };
            let bypassed = no_proxy.as_deref().is_some_and(|rule| {
                destination
                    .host_str()
                    .is_some_and(|host| matches_no_proxy(rule, host))
            });
            ProviderProxyDiagnostic {
                route: if bypassed {
                    ProxyDiagnosticRoute::Bypassed
                } else {
                    ProxyDiagnosticRoute::ProxyConfigured
                },
                source: ProxySource::ProcessStandard,
                variable: Some(candidate.variable.as_str().to_owned()),
                scheme: Some(candidate.secret_url.scheme()),
                auth_configured: Some(candidate.secret_url.auth_configured()),
            }
        }
    }
}

/// Human-readable one-line Doctor summary derived from a diagnostic.
pub fn format_provider_proxy_diagnostic(diagnostic: &ProviderProxyDiagnostic) -> String {
    let state = match diagnostic.route {
        ProxyDiagnosticRoute::ProxyConfigured => "configured",
        ProxyDiagnosticRoute::Bypassed => "inherited (bypassed for selected endpoint)",
        ProxyDiagnosticRoute::Direct => "direct (no configured route)",
    };
    let source = match diagnostic.source {
        ProxySource::UserFile => "user file".to_owned(),
        ProxySource::ProcessVesicle => "process".to_owned(),
        ProxySource::ProcessStandard => format!(
            "inherited ({})",
            diagnostic.variable.as_deref().unwrap_or("env")
        ),
        ProxySource::None => "no configured route".to_owned(),
    };
    let detail = match diagnostic.scheme {
        Some(scheme) => format!(
            "; {}; {}",
            scheme.as_str(),
            if diagnostic.auth_configured == Some(true) {
                "authentication configured"
            } else {
                "no authentication"
            }
        ),
        None => String::new(),
    };
    format!("Provider proxy: {state} ({source}{detail})")
}

pub(crate) struct ParsedProxyEndpoint {
    pub scheme: ProxyScheme,
    pub host: String,
    pub port: u16,
    pub basic_auth_header: Option<String>,
}

pub(crate) fn parse_proxy_endpoint(
    secret_url: &SecretProxyUrl,
) -> Result<ParsedProxyEndpoint, ProviderError> {
    let parsed = Url::parse(secret_url.as_transport_url()).map_err(|_| invalid_proxy_config())?;
    let host = parsed
        .host_str()
        .map(strip_ipv6_brackets)
        .filter(|h| !h.is_empty())
        .ok_or_else(invalid_proxy_config)?
        .to_owned();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(invalid_proxy_config)?;
    let basic_auth_header = if secret_url.auth_configured() {
        let user = percent_decode(parsed.username());
        let pass = percent_decode(parsed.password().unwrap_or(""));
        let encoded = BASE64_STANDARD.encode(format!("{user}:{pass}").as_bytes());
        Some(format!("Basic {encoded}"))
    } else {
        None
    };
    Ok(ParsedProxyEndpoint {
        scheme: secret_url.scheme(),
        host,
        port,
        basic_auth_header,
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Build a test-only `rustls::ClientConfig` trusting custom PEM root certificates.
/// Returns `Ok(None)` when `tls_ca_pems` is empty (so production uses native system roots).
pub(crate) fn build_custom_tls_config(
    tls_ca_pems: &[String],
) -> Result<Option<Arc<ClientConfig>>, ProviderError> {
    if tls_ca_pems.is_empty() {
        return Ok(None);
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore::empty();
    let mut loaded = 0usize;
    for pem in tls_ca_pems {
        for cert in CertificateDer::pem_slice_iter(pem.as_bytes()) {
            let der = cert.map_err(|_| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "Invalid custom TLS root certificate PEM.",
                )
            })?;
            roots.add(der).map_err(|_| {
                ProviderError::new(
                    ProviderErrorKind::InvalidRequest,
                    "Failed to add custom TLS root certificate.",
                )
            })?;
            loaded += 1;
        }
    }
    if loaded == 0 {
        return Err(ProviderError::new(
            ProviderErrorKind::InvalidRequest,
            "Custom TLS root certificate PEM contained no certificates.",
        ));
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Some(Arc::new(config)))
}
