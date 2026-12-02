use std::{collections::BTreeSet, time::Duration};

use icu_collator::Collator;
use reqwest::{Client, Proxy, header::HeaderValue, redirect::Policy};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use crate::{ConfigError, dotenv::config_space, proxy};

const RESPONSE_LIMIT: usize = 1_000_000;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryResult {
    pub base_url: String,
    pub endpoint: String,
    pub models: Vec<String>,
}

pub async fn discover_openai_models(
    base_url: &str,
    key: &str,
    proxy: Option<&str>,
    auth_method: Option<&str>,
) -> Result<DiscoveryResult, ConfigError> {
    if key.trim_matches(config_space).is_empty() {
        return Err("discovery.missing_key".into());
    }
    let endpoint = normalize_endpoint(base_url)?;
    let mut target = endpoint.clone();
    target
        .path_segments_mut()
        .map_err(|_| "discovery.invalid_url")?
        .push("models");
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut client = Client::builder()
        .timeout(Duration::from_secs(12))
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy();
    let selected_proxy = match proxy {
        Some(proxy) => Some(proxy::parse(proxy).ok_or("discovery.invalid_proxy")?),
        None => proxy::discovery_proxy(&target)?,
    };
    if let Some(parsed) = selected_proxy {
        client = client.proxy(Proxy::all(parsed).map_err(|_| "discovery.invalid_proxy")?);
    }
    let request = client
        .build()
        .map_err(|_| "discovery.client_failed")?
        .get(target.clone())
        .header("accept", "*/*")
        .header("content-type", "application/json")
        .header("user-agent", "Prism-Vesicle");
    let request = match auth_method.unwrap_or("bearer") {
        "bearer" => request.bearer_auth(key),
        method @ ("x-api-key" | "x-goog-api-key") => {
            let mut value = HeaderValue::from_str(key).map_err(|_| "discovery.invalid_key")?;
            value.set_sensitive(true);
            request.header(method, value)
        }
        _ => return Err("discovery.unsupported_auth".into()),
    };
    let mut response = request.send().await.map_err(network_error)?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            300..=399 => "discovery.redirect_refused",
            401 | 403 => "discovery.authentication_rejected",
            407 => "discovery.proxy_authentication_required",
            404 => "discovery.models_endpoint_missing",
            429 => "discovery.rate_limited",
            _ => "discovery.http_failed",
        }
        .into());
    }
    if response
        .content_length()
        .is_some_and(|length| length > RESPONSE_LIMIT as u64)
    {
        return Err("discovery.response_too_large".into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network_error)? {
        if chunk.len() > RESPONSE_LIMIT - body.len() {
            return Err("discovery.response_too_large".into());
        }
        body.extend_from_slice(&chunk);
    }
    let document: Value =
        serde_json::from_slice(&body).map_err(|_| "discovery.invalid_response")?;
    let mut unique = BTreeSet::new();
    let mut models: Vec<_> = document["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["id"].as_str())
        .map(|value| value.trim_matches(config_space))
        .filter(|value| !value.is_empty())
        .filter(|value| *value != key && (key.len() < 8 || !value.contains(key)))
        .filter(|value| unique.insert(*value))
        .collect();
    if models.is_empty() {
        return Err("discovery.no_models".into());
    }
    let collator = Collator::try_new(Default::default(), Default::default())
        .map_err(|_| "discovery.sort_unavailable")?;
    models.sort_by(|left, right| collator.compare(left, right));
    Ok(DiscoveryResult {
        base_url: endpoint.into(),
        endpoint: target.into(),
        models: models.into_iter().map(str::to_owned).collect(),
    })
}

fn network_error(error: reqwest::Error) -> ConfigError {
    if error.is_timeout() {
        "discovery.timeout".into()
    } else {
        "discovery.network_failed".into()
    }
}

fn normalize_endpoint(input: &str) -> Result<Url, ConfigError> {
    let mut url =
        Url::parse(input.trim_matches(config_space)).map_err(|_| "discovery.invalid_url")?;
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err("discovery.invalid_url".into());
    }
    match (url.scheme(), url.host_str()) {
        ("https", _) | ("http", Some("localhost" | "127.0.0.1" | "[::1]")) => {}
        ("http", _) => return Err("discovery.remote_http".into()),
        _ => return Err("discovery.invalid_url".into()),
    }
    url.set_query(None);
    url.set_fragment(None);
    let path = url.path().trim_end_matches('/');
    let path = if path.to_ascii_lowercase().ends_with("/v1") {
        path.to_owned()
    } else {
        let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
        format!(
            "{}/v1",
            if parts.is_empty() {
                String::new()
            } else {
                format!("/{}", parts.join("/"))
            }
        )
    };
    url.set_path(&path);
    Ok(url)
}
