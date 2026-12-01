use std::io::{self, Read};

use reqwest::{Url, header::HeaderValue};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Credentials {
    base_url: String,
    model: String,
    api_key: String,
}

pub(super) struct Provider {
    pub model: String,
    pub endpoint: Url,
    pub authorization: HeaderValue,
    pub fingerprint: String,
}

pub(super) fn read() -> Result<Provider, &'static str> {
    let mut bytes = Vec::new();
    io::stdin()
        .take(16 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "live.input_failed")?;
    if bytes.len() > 16 * 1024 {
        return Err("live.invalid_configuration");
    }
    let config: Credentials =
        serde_json::from_slice(&bytes).map_err(|_| "live.invalid_configuration")?;
    resolve(config)
}

fn resolve(config: Credentials) -> Result<Provider, &'static str> {
    let mut endpoint = Url::parse(&config.base_url).map_err(|_| "live.invalid_endpoint")?;
    if endpoint.scheme() != "https"
        || endpoint.host_str() != Some("api.deepseek.com")
        || endpoint.port().is_some()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || !matches!(endpoint.path().trim_end_matches('/'), "" | "/v1")
    {
        return Err("live.invalid_endpoint");
    }
    if !matches!(
        config.model.as_str(),
        "deepseek-v4-flash" | "deepseek-flash"
    ) || config.api_key.trim().is_empty()
    {
        return Err("live.invalid_configuration");
    }
    endpoint.set_path(&format!(
        "{}/chat/completions",
        endpoint.path().trim_end_matches('/')
    ));
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", config.api_key))
        .map_err(|_| "live.invalid_configuration")?;
    authorization.set_sensitive(true);
    let fingerprint = Sha256::digest(format!("{}\0{}", endpoint, config.model).as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(Provider {
        model: config.model,
        endpoint,
        authorization,
        fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentialed_requests_are_bound_to_official_https_endpoint() {
        let config = |base_url: &str| Credentials {
            base_url: base_url.into(),
            model: "deepseek-v4-flash".into(),
            api_key: "temporary-fixture".into(),
        };
        let target = resolve(config("https://api.deepseek.com/v1/")).unwrap();
        assert_eq!(
            target.endpoint.as_str(),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert!(target.authorization.is_sensitive());
        for url in [
            "http://api.deepseek.com/v1",
            "https://api.deepseek.com.example.net",
            "https://api.deepseek.com@localhost",
            "https://api.deepseek.com/path",
        ] {
            assert!(matches!(resolve(config(url)), Err("live.invalid_endpoint")));
        }
    }
}
