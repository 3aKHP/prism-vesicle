//! Shared HTTP transport: rustls ring client, timeouts, cancellation, bounded retry,
//! `Retry-After` handling, and secret-scrubbed transport diagnostics.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{
    Certificate, Client, Method, Proxy, Response,
    header::{HeaderMap, HeaderName, HeaderValue},
    redirect::Policy,
};

use crate::{
    error::{ProviderError, ProviderErrorKind, redact_secrets},
    proxy::{DirectReason, ProviderProxyRoute, ProxyAuth, ProxySource, validate_proxy_url},
    types::{CancelToken, ProviderRetryInfo, RetryObserver, RetryPolicy},
};

pub type AttemptHeaderFn = (&'static str, fn(u32) -> String);

pub struct TransportOptions<'a> {
    pub provider_id: &'a str,
    pub retry_policy: RetryPolicy,
    pub cancel: Option<&'a CancelToken>,
    pub on_retry: Option<&'a RetryObserver>,
    pub secrets: &'a [&'a str],
    pub proxy_active: bool,
    pub attempt_header: Option<AttemptHeaderFn>,
}

pub fn build_http_client(
    connect_timeout: Duration,
    request_timeout: Duration,
    proxy_url: Option<&str>,
) -> Result<Client, ProviderError> {
    let route = match proxy_url {
        Some(raw) => {
            let secret_url = validate_proxy_url(raw)?;
            let auth = if secret_url.auth_configured() {
                ProxyAuth::Basic
            } else {
                ProxyAuth::None
            };
            ProviderProxyRoute::Proxy {
                secret_url,
                source: ProxySource::ProcessVesicle,
                auth,
            }
        }
        None => ProviderProxyRoute::Direct {
            reason: DirectReason::None,
        },
    };
    build_http_client_for_route(connect_timeout, request_timeout, &route, &[])
}

pub fn build_http_client_for_route(
    connect_timeout: Duration,
    request_timeout: Duration,
    route: &ProviderProxyRoute,
    tls_ca_pems: &[String],
) -> Result<Client, ProviderError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut builder = Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy();
    for pem in tls_ca_pems {
        let cert = Certificate::from_pem(pem.as_bytes()).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::InvalidRequest,
                "Invalid custom TLS root certificate PEM.",
            )
        })?;
        builder = builder.add_root_certificate(cert);
    }
    let proxy_active = route.is_proxy();
    if let Some(secret_url) = route.secret_url() {
        let proxy = Proxy::all(secret_url.as_transport_url()).map_err(|_| {
            ProviderError::new(
                ProviderErrorKind::NetworkError,
                "Provider proxy URL is invalid. Set VESICLE_PROVIDER_PROXY to a complete http:// or https:// URL.",
            )
            .with_code("invalid_proxy_config")
            .with_retryable(false)
        })?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|err| {
        let message = if proxy_active {
            "Failed to build proxied provider HTTP client.".to_owned()
        } else {
            format!(
                "Failed to build provider HTTP client: {}",
                redact_secrets(&err.to_string(), &[])
            )
        };
        ProviderError::new(ProviderErrorKind::NetworkError, message)
    })
}

/// Send an HTTP request with bounded pre-consumption retries on connection errors,
/// HTTP 408, HTTP 429, and HTTP 5xx. Never retries non-retryable 4xx, proxy 407,
/// or host cancellation.
pub async fn send_with_retry(
    client: &Client,
    method: Method,
    url: &str,
    base_headers: &HeaderMap,
    body: Option<&[u8]>,
    options: &TransportOptions<'_>,
) -> Result<Response, ProviderError> {
    let mut retries: u32 = 0;

    loop {
        if options.cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(ProviderError::cancelled(Some(options.provider_id)));
        }

        let mut headers = base_headers.clone();
        if let Some((name, value_fn)) = options.attempt_header
            && let Ok(val) = HeaderValue::from_str(&value_fn(retries))
        {
            headers.insert(HeaderName::from_static(name), val);
        }

        let mut request = client.request(method.clone(), url).headers(headers);
        if let Some(payload) = body {
            request = request.body(payload.to_vec());
        }

        let send_result = match options.cancel {
            Some(cancel) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        return Err(ProviderError::cancelled(Some(options.provider_id)));
                    }
                    result = request.send() => result,
                }
            }
            None => request.send().await,
        };

        match send_result {
            Ok(response) => {
                let status = response.status().as_u16();
                if options.proxy_active && status == 407 {
                    return Err(ProviderError::new(
                        ProviderErrorKind::HttpError,
                        "Provider proxy authentication failed.",
                    )
                    .with_provider(options.provider_id)
                    .with_status(407)
                    .with_code("proxy_authentication_required")
                    .with_retryable(false));
                }

                if !is_retryable_status(status) || retries >= options.retry_policy.max_retries {
                    return Ok(response);
                }

                let delay_ms = retry_delay_ms(&response, retries, options.retry_policy);
                if let Some(observer) = options.on_retry {
                    observer(ProviderRetryInfo {
                        attempt: retries + 1,
                        max_retries: options.retry_policy.max_retries,
                        delay_ms,
                        status: Some(status),
                    });
                }
                drop(response);
                cancellable_sleep(delay_ms, options.cancel, options.provider_id).await?;
                retries += 1;
            }
            Err(err) => {
                if options.cancel.is_some_and(CancelToken::is_cancelled) {
                    return Err(ProviderError::cancelled(Some(options.provider_id)));
                }
                if options.proxy_active && is_proxy_auth_required_error(&err) {
                    return Err(ProviderError::new(
                        ProviderErrorKind::HttpError,
                        "Provider proxy authentication failed.",
                    )
                    .with_provider(options.provider_id)
                    .with_status(407)
                    .with_code("proxy_authentication_required")
                    .with_retryable(false));
                }
                if retries >= options.retry_policy.max_retries {
                    let attempts = retries + 1;
                    let message = if options.proxy_active {
                        "Provider proxy connection failed.".to_owned()
                    } else {
                        let detail = redact_secrets(&err.to_string(), options.secrets);
                        format!(
                            "Provider network request failed after {attempts} attempts: {detail}"
                        )
                    };
                    let mut error = ProviderError::new(ProviderErrorKind::NetworkError, message)
                        .with_provider(options.provider_id)
                        .with_retryable(true)
                        .with_attempts(attempts);
                    if options.proxy_active {
                        error = error.with_code("proxy_connect_failed");
                    }
                    return Err(error);
                }

                let delay_ms = exponential_delay_ms(retries, options.retry_policy);
                if let Some(observer) = options.on_retry {
                    observer(ProviderRetryInfo {
                        attempt: retries + 1,
                        max_retries: options.retry_policy.max_retries,
                        delay_ms,
                        status: None,
                    });
                }
                cancellable_sleep(delay_ms, options.cancel, options.provider_id).await?;
                retries += 1;
            }
        }
    }
}

/// Read an entire HTTP response body while respecting host cancellation and secret/proxy sanitization.
pub async fn read_bytes_cancellable(
    response: Response,
    cancel: Option<&CancelToken>,
    provider_id: &str,
    secrets: &[&str],
    proxy_active: bool,
) -> Result<Vec<u8>, ProviderError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(ProviderError::cancelled(Some(provider_id)));
    }
    let result = match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    return Err(ProviderError::cancelled(Some(provider_id)));
                }
                bytes = response.bytes() => bytes,
            }
        }
        None => response.bytes().await,
    };
    match result {
        Ok(bytes) => Ok(bytes.to_vec()),
        Err(err) => {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(ProviderError::cancelled(Some(provider_id)));
            }
            let message = if proxy_active {
                "Provider proxy response read failed.".to_owned()
            } else {
                redact_secrets(&err.to_string(), secrets)
            };
            Err(ProviderError::new(ProviderErrorKind::NetworkError, message)
                .with_provider(provider_id)
                .with_retryable(true))
        }
    }
}

/// Read the next HTTP chunk while respecting host cancellation.
pub async fn next_chunk_cancellable(
    response: &mut Response,
    cancel: Option<&CancelToken>,
    provider_id: &str,
    secrets: &[&str],
    proxy_active: bool,
) -> Result<Option<Vec<u8>>, ProviderError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(ProviderError::cancelled(Some(provider_id)));
    }
    let result = match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => {
                    return Err(ProviderError::cancelled(Some(provider_id)));
                }
                chunk = response.chunk() => chunk,
            }
        }
        None => response.chunk().await,
    };
    match result {
        Ok(Some(bytes)) => Ok(Some(bytes.to_vec())),
        Ok(None) => Ok(None),
        Err(err) => {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(ProviderError::cancelled(Some(provider_id)));
            }
            let message = if proxy_active {
                "Provider proxy stream failed.".to_owned()
            } else {
                format!(
                    "Provider stream failed: {}",
                    redact_secrets(&err.to_string(), secrets)
                )
            };
            Err(ProviderError::new(ProviderErrorKind::StreamError, message)
                .with_provider(provider_id)
                .with_retryable(true))
        }
    }
}

pub(crate) fn is_proxy_auth_required_error(err: &reqwest::Error) -> bool {
    if err.status().is_some_and(|s| s.as_u16() == 407) {
        return true;
    }
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(source) = current {
        let text = source.to_string().to_ascii_lowercase();
        if text.contains("proxy authorization required")
            || text.contains("proxy authentication required")
            || (text.contains("proxy") && text.contains("407"))
            || (text.contains("tunnel") && text.contains("407"))
        {
            return true;
        }
        current = source.source();
    }
    false
}

pub fn is_retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || status >= 500
}

pub fn exponential_delay_ms(retry: u32, policy: RetryPolicy) -> u64 {
    let shift = retry.min(20);
    let factor = 1u64 << shift;
    let raw = policy
        .base_delay_ms
        .saturating_mul(factor)
        .min(policy.max_delay_ms);
    let jitter = 0.9 + random_unit() * 0.2;
    ((raw as f64 * jitter).round() as u64).min(policy.max_delay_ms)
}

fn retry_delay_ms(response: &Response, retry: u32, policy: RetryPolicy) -> u64 {
    if let Some(header) = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        && let Some(ms) = parse_retry_after_ms(header, now_epoch_ms())
    {
        return ms.min(policy.max_delay_ms);
    }
    exponential_delay_ms(retry, policy)
}

pub fn parse_retry_after_ms(value: &str, now_ms: i64) -> Option<u64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(seconds) = trimmed.parse::<f64>()
        && seconds.is_finite()
        && seconds >= 0.0
    {
        return Some((seconds * 1_000.0).round() as u64);
    }
    let parsed = chrono::DateTime::parse_from_rfc2822(trimmed)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(trimmed))
        .ok()?;
    let delta = parsed.timestamp_millis().saturating_sub(now_ms);
    Some(delta.max(0) as u64)
}

pub(crate) async fn cancellable_sleep(
    delay_ms: u64,
    cancel: Option<&CancelToken>,
    provider_id: &str,
) -> Result<(), ProviderError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(ProviderError::cancelled(Some(provider_id)));
    }
    if delay_ms == 0 {
        return Ok(());
    }
    let sleep = tokio::time::sleep(Duration::from_millis(delay_ms));
    match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => Err(ProviderError::cancelled(Some(provider_id))),
                _ = sleep => Ok(()),
            }
        }
        None => {
            sleep.await;
            Ok(())
        }
    }
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn random_unit() -> f64 {
    let mut buf = [0u8; 4];
    if getrandom::fill(&mut buf).is_ok() {
        f64::from(u32::from_le_bytes(buf)) / f64::from(u32::MAX)
    } else {
        0.5
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_retry_after_seconds_and_http_date() {
        assert_eq!(parse_retry_after_ms("3", 1_000), Some(3_000));
        assert_eq!(parse_retry_after_ms("0.5", 1_000), Some(500));
        assert_eq!(parse_retry_after_ms("-2", 1_000), None);

        // RFC 2822 / HTTP-date 5 seconds in the future
        let target = chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2026 07:28:05 GMT").unwrap();
        let now_ms = target.timestamp_millis() - 5_000;
        assert_eq!(
            parse_retry_after_ms("Wed, 21 Oct 2026 07:28:05 GMT", now_ms),
            Some(5_000)
        );
    }
}
