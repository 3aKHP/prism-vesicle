use crate::{
    completion::{Completion, Message, ToolDefinition},
    stream,
};
use serde_json::{Value, json};
use std::time::Duration;

pub(super) enum Target {
    Loopback(u16),
    Live(crate::live::Provider),
}

impl Target {
    pub fn fingerprint(&self) -> Option<&str> {
        match self {
            Self::Live(value) => Some(&value.fingerprint),
            Self::Loopback(_) => None,
        }
    }
}

fn message(value: &Message<'_>) -> Value {
    match value {
        Message::System(content) => json!({"role":"system","content":content}),
        Message::User(content) => json!({"role":"user","content":content}),
        Message::AssistantCall { content, call } => json!({
            "role":"assistant","content":if content.is_empty(){None}else{Some(content)},
            "tool_calls":[{"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}}]
        }),
        Message::Tool { id, content } => json!({"role":"tool","tool_call_id":id,"content":content}),
    }
}

pub(super) async fn generate(
    target: &Target,
    messages: &[Message<'_>],
    tools: &[ToolDefinition],
    forced_tool: Option<&str>,
) -> Result<Completion, &'static str> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| "probe.tls_provider_failed")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(if matches!(target, Target::Live(_)) {
            25
        } else {
            8
        }))
        .build()
        .map_err(|_| "probe.client_failed")?;
    let messages: Vec<_> = messages.iter().map(message).collect();
    let tools: Vec<_> = tools.iter().map(|tool| json!({"type":"function","function":{"name":tool.name,"parameters":tool.schema}})).collect();
    let mut request = json!({"model":"oracle-model","messages":messages,"stream":true});
    if !tools.is_empty() {
        request["tools"] = json!(tools);
    }
    if let Some(name) = forced_tool {
        request["tool_choice"] = json!({"type":"function","function":{"name":name}});
    }
    let outgoing = match target {
        Target::Loopback(port) => {
            client.post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        }
        Target::Live(provider) => {
            request["model"] = json!(provider.model);
            request["max_tokens"] = json!(256);
            request["thinking"] = json!({"type":"disabled"});
            if request.get("tools").is_some() {
                request["tool_choice"] =
                    json!({"type":"function","function":{"name":"write_file"}});
            }
            client.post(provider.endpoint.clone()).header(
                reqwest::header::AUTHORIZATION,
                provider.authorization.clone(),
            )
        }
    };
    let response = outgoing
        .json(&request)
        .send()
        .await
        .map_err(|_| "probe.request_failed")?;
    if !response.status().is_success() {
        return Err("probe.http_status");
    }
    let mime = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split(';').next())
        .unwrap_or("");
    if !mime.trim().eq_ignore_ascii_case("text/event-stream") {
        return Err("probe.expected_sse");
    }
    stream::read(response).await
}
