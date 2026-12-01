//! A loopback Responses websocket attempt with an explicit terminal commit.
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

use crate::completion::{Completion, ToolCall};

const MAX_BYTES: usize = 128 * 1024;

pub(super) async fn attempt(port: u16, prompt: &str) -> Result<Completion, &'static str> {
    tokio::time::timeout(Duration::from_secs(8), read(port, prompt))
        .await
        .map_err(|_| "ws.timeout")?
}

async fn read(port: u16, prompt: &str) -> Result<Completion, &'static str> {
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_BYTES))
        .max_message_size(Some(MAX_BYTES));
    let (mut socket, _) = connect_async_with_config(
        format!("ws://127.0.0.1:{port}/v1/responses"),
        Some(config),
        true,
    )
    .await
    .map_err(|_| "ws.connect_failed")?;
    let request = json!({"type":"response.create","model":"oracle-model","input":[
        {"role":"user","content":prompt}],"tools":[{
        "type":"function","name":"write_file","parameters":{"type":"object","properties":{
            "path":{"type":"string"},"content":{"type":"string"}}, "required":["path","content"]}}]});
    socket
        .send(Message::Text(request.to_string().into()))
        .await
        .map_err(|_| "ws.send_failed")?;
    let mut bytes = 0;
    let mut state = Round::default();
    while let Some(frame) = socket.next().await {
        match frame.map_err(|_| "ws.read_failed")? {
            Message::Text(text) => {
                bytes += text.len();
                if bytes > MAX_BYTES {
                    return Err("ws.response_limit");
                }
                let event = serde_json::from_str(&text).map_err(|_| "ws.invalid_event")?;
                if let Some(call) = state.absorb(event)? {
                    let _ = socket.close(None).await;
                    return Ok(Completion {
                        content: String::new(),
                        tool_calls: vec![call],
                        finish_reason: Some("tool_calls".into()),
                    });
                }
            }
            Message::Close(_) => {
                let _ = socket.flush().await;
                break;
            }
            Message::Ping(_) => socket.flush().await.map_err(|_| "ws.send_failed")?,
            Message::Pong(_) => (),
            _ => return Err("ws.invalid_frame"),
        }
    }
    Err("ws.missing_terminal")
}

#[derive(Default)]
struct Round {
    response: Option<String>,
    item: Option<Value>,
    arguments: String,
    arguments_done: bool,
    final_item: Option<Value>,
}

impl Round {
    fn absorb(&mut self, value: Value) -> Result<Option<ToolCall>, &'static str> {
        let invalid = "ws.invalid_event";
        match value["type"].as_str() {
            Some("response.created") if self.response.is_none() => {
                let id = value["response"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or(invalid)?;
                if value["response"]["status"] != "in_progress" {
                    return Err(invalid);
                }
                self.response = Some(id.into());
            }
            Some("response.output_item.added")
                if self.response.is_some() && self.item.is_none() =>
            {
                let item = &value["item"];
                if value["output_index"] != 0
                    || item["type"] != "function_call"
                    || item["status"] != "in_progress"
                    || item["arguments"] != ""
                    || item["id"].as_str().is_none_or(str::is_empty)
                    || !matches!(item["call_id"].as_str(), Some(id) if ToolCall::valid_id(id))
                    || item["name"].as_str().is_none_or(str::is_empty)
                {
                    return Err(invalid);
                }
                self.item = Some(item.clone());
            }
            Some("response.function_call_arguments.delta")
                if !self.arguments_done && self.matches_item(&value) =>
            {
                self.arguments
                    .push_str(value["delta"].as_str().ok_or(invalid)?);
            }
            Some("response.function_call_arguments.done")
                if !self.arguments_done && self.matches_item(&value) =>
            {
                if value["arguments"] != self.arguments
                    || !serde_json::from_str::<Value>(&self.arguments)
                        .is_ok_and(|arguments| arguments.is_object())
                {
                    return Err(invalid);
                }
                self.arguments_done = true;
            }
            Some("response.output_item.done")
                if self.arguments_done && self.final_item.is_none() =>
            {
                let initial = self.item.as_ref().ok_or(invalid)?;
                let item = &value["item"];
                if value["output_index"] != 0
                    || item["status"] != "completed"
                    || item["arguments"] != self.arguments
                    || ["id", "type", "name", "call_id"]
                        .iter()
                        .any(|key| item[key] != initial[key])
                {
                    return Err(invalid);
                }
                self.final_item = Some(item.clone());
            }
            Some("response.completed") => {
                let final_item = self.final_item.as_ref().ok_or(invalid)?;
                let response = &value["response"];
                if response["id"].as_str() != self.response.as_deref()
                    || response["status"] != "completed"
                    || !matches!(response["output"].as_array().map(Vec::as_slice), Some([item]) if item == final_item)
                {
                    return Err(invalid);
                }
                return Ok(Some(ToolCall {
                    id: final_item["call_id"].as_str().ok_or(invalid)?.into(),
                    name: final_item["name"].as_str().ok_or(invalid)?.into(),
                    arguments: self.arguments.clone(),
                }));
            }
            _ => return Err(invalid),
        }
        Ok(None)
    }

    fn matches_item(&self, value: &Value) -> bool {
        value["output_index"] == 0
            && self
                .item
                .as_ref()
                .is_some_and(|item| value["item_id"] == item["id"])
    }
}
