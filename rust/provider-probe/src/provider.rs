use crate::{completion::Completion, stream};
use serde_json::{Value, json};
use std::time::Duration;

async fn generate(
    port: u16,
    messages: &[Value],
    harness: Option<&crate::harness::Harness>,
) -> Result<Completion, &'static str> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| "probe.tls_provider_failed")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|_| "probe.client_failed")?;
    let mut tools = Vec::new();
    if harness.is_none_or(|value| value.write_file) {
        tools.push(
            json!({"type":"function","function":{"name":"write_file","parameters":{
                "type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},
                "required":["path","content"]
            }}}),
        );
    }
    if let Some(value) = harness.filter(|value| !value.stop_gates.is_empty()) {
        tools.push(json!({"type":"function","function":{"name":"request_confirmation","parameters":{
            "type":"object","properties":{"gate":{"type":"string","enum":value.stop_gates},"summary":{"type":"string"}},
            "required":["gate","summary"],"additionalProperties":false
        }}}));
    }
    let request = json!({"model":"oracle-model","messages":messages,"tools":tools,"stream":true});
    let response = client
        .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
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

pub(super) async fn first(port: u16) -> Result<Completion, &'static str> {
    start(port, crate::PROMPT, None).await
}

fn system_messages(harness: Option<&crate::harness::Harness>) -> Vec<Value> {
    harness
        .into_iter()
        .map(|value| json!({"role":"system","content":value.system_prompt}))
        .collect()
}

pub(super) async fn start(
    port: u16,
    prompt: &str,
    harness: Option<&crate::harness::Harness>,
) -> Result<Completion, &'static str> {
    let mut messages = system_messages(harness);
    messages.push(json!({"role":"user","content":prompt}));
    generate(port, &messages, harness).await
}

pub(super) async fn continue_after(
    port: u16,
    prompt: &str,
    content: &str,
    call: &crate::completion::ToolCall,
    result: &str,
    harness: Option<&crate::harness::Harness>,
    follow_up: Option<&str>,
) -> Result<Completion, &'static str> {
    let mut messages = system_messages(harness);
    messages.extend([
        json!({"role":"user","content":prompt}),
        json!({"role":"assistant","content":if content.is_empty(){None}else{Some(content)},
            "tool_calls":[{"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}}]}),
        json!({"role":"tool","tool_call_id":call.id,"content":result}),
    ]);
    if let Some(content) = follow_up {
        messages.push(json!({"role":"user","content":content}));
    }
    generate(port, &messages, harness).await
}
