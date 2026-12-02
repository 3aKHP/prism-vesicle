use std::env;

use url::Url;

use crate::{
    ConfigError, Dotenv,
    dotenv::{PROXY_KEY, config_space},
};

pub(super) fn parse(value: &str) -> Option<Url> {
    let mut url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !matches!(url.path(), "" | "/")
        || url.query().is_some_and(|query| !query.is_empty())
        || url.fragment().is_some_and(|fragment| !fragment.is_empty())
    {
        return None;
    }
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

fn variables(destination: &Url) -> [&'static str; 2] {
    if matches!(destination.scheme(), "https" | "wss") {
        ["https_proxy", "HTTPS_PROXY"]
    } else {
        ["http_proxy", "HTTP_PROXY"]
    }
}

fn bypassed(destination: &Url, use_endpoint_port: bool) -> bool {
    let Some(host) = destination.host_str() else {
        return false;
    };
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    read_env("NO_PROXY")
        .or_else(|| read_env("no_proxy"))
        .is_some_and(|value| {
            value.split(',').any(|entry| {
                let entry = entry.trim_matches(config_space).to_ascii_lowercase();
                entry == "*"
                    || host == entry
                    || (use_endpoint_port
                        && (host == entry.trim_matches(['[', ']'])
                            || endpoint_bypass(&entry, &host, destination.port_or_known_default())))
                    || entry
                        .strip_prefix('.')
                        .is_some_and(|suffix| host == suffix || host.ends_with(&entry))
            })
        })
}

fn endpoint_bypass(entry: &str, host: &str, port: Option<u16>) -> bool {
    let Some((name, explicit_port)) = entry.rsplit_once(':') else {
        return false;
    };
    port.is_some_and(|port| explicit_port.parse::<u16>().ok() == Some(port))
        && host == name.trim_matches(['[', ']'])
}

pub(super) fn discovery_proxy(destination: &Url) -> Result<Option<Url>, ConfigError> {
    if bypassed(destination, true) {
        return Ok(None);
    }
    // A configured route must be valid before an authenticated request starts.
    // Bun HTTP chooses the first inherited variable, then validates it.
    variables(destination)
        .into_iter()
        .find_map(read_env)
        .map(|value| parse(&value).ok_or_else(|| "discovery.invalid_proxy".into()))
        .transpose()
}

pub fn provider_proxy_diagnostic(destination: &str, environment: &Dotenv) -> String {
    const DIRECT: &str = "direct (no configured route)";
    let Ok(destination) = Url::parse(destination) else {
        return DIRECT.into();
    };
    if let Some(value) = environment.explicit_provider_proxy() {
        let Some(url) = parse(&value) else {
            return "invalid (set VESICLE_PROVIDER_PROXY to a complete http:// or https:// URL)"
                .into();
        };
        let source = if environment
            .file_value(PROXY_KEY)
            .is_some_and(|value| !value.trim_matches(config_space).is_empty())
        {
            "user file"
        } else {
            "process"
        };
        return format!(
            "configured ({source}; {}; {})",
            url.scheme(),
            authentication(&url)
        );
    }
    let Some((url, variable)) = variables(&destination).into_iter().find_map(|variable| {
        read_env(variable)
            .and_then(|value| parse(&value))
            .map(|url| (url, variable))
    }) else {
        return DIRECT.into();
    };
    let state = if bypassed(&destination, false) {
        "inherited (bypassed for selected endpoint)"
    } else {
        "configured"
    };
    format!(
        "{state} (inherited ({variable}); {}; {})",
        url.scheme(),
        authentication(&url)
    )
}

fn authentication(url: &Url) -> &'static str {
    if url.username().is_empty() && url.password().is_none_or(str::is_empty) {
        "no authentication"
    } else {
        "authentication configured"
    }
}

fn read_env(name: &str) -> Option<String> {
    let value = env::var(name).ok()?;
    let value = value.trim_matches(config_space);
    (!value.is_empty()).then(|| value.to_owned())
}
