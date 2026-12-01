use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::{
    client::{self, Connection, Era},
    scenarios,
};

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Negotiation {
    Legacy,
    Modern,
    Auto,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    id: String,
    url: String,
    negotiation: Negotiation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    servers: Vec<Server>,
}

impl Server {
    async fn connect(&self) -> Result<Connection, &'static str> {
        let era = match self.negotiation {
            Negotiation::Legacy => Era::Legacy,
            Negotiation::Modern => Era::Modern,
            Negotiation::Auto => return client::autodetect(&self.url).await,
        };
        client::connect(&self.url, &BTreeMap::new(), era, false).await
    }
}

pub(super) async fn run(
    input: &[u8],
    left_name: &str,
    right_name: &str,
) -> Result<Value, &'static str> {
    let config: Config = serde_json::from_slice(input).map_err(|_| "probe.invalid_registry")?;
    let [left, right]: [Server; 2] = config
        .servers
        .try_into()
        .map_err(|_| "probe.invalid_registry")?;
    let valid_id = |id: &str| {
        !id.is_empty()
            && id.len() <= 32
            && id
                .bytes()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'-')
    };
    if !valid_id(&left.id) || !valid_id(&right.id) || left.id == right.id || left.url == right.url {
        return Err("probe.invalid_registry");
    }
    let registry = BTreeMap::from([(left.id.as_str(), &left), (right.id.as_str(), &right)]);
    if left_name == right_name {
        return Err("probe.invalid_registry");
    }
    let left = registry.get(left_name).ok_or("probe.unknown_server")?;
    let right = registry.get(right_name).ok_or("probe.unknown_server")?;
    let left = left.connect().await?;
    let right = right.connect().await;
    match right {
        Ok(right) => scenarios::use_pair([(left_name, left), (right_name, right)]).await,
        Err(error) => {
            let _ = client::close(left).await;
            Err(error)
        }
    }
}
