use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sse_stream::SseStream;

const MAX_STREAM_BYTES: usize = 256 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Completion {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    finish_reason: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Deserialize)]
struct Chunk {
    error: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    index: usize,
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delta {
    role: Option<String>,
    content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<CallDelta>,
}

#[derive(Deserialize)]
struct CallDelta {
    index: usize,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Default)]
struct Attempt {
    content: String,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    has_call: bool,
    finish_reason: Option<String>,
}

impl Attempt {
    fn absorb(&mut self, payload: &str) -> Result<(), &'static str> {
        let chunk: Chunk = serde_json::from_str(payload).map_err(|_| "probe.invalid_chunk")?;
        if chunk.error.is_some() {
            return Err("probe.provider_error");
        }
        let [choice]: [Choice; 1] = chunk
            .choices
            .try_into()
            .map_err(|_| "probe.unsupported_choice")?;
        if choice.index != 0
            || self.finish_reason.is_some()
            || choice
                .delta
                .role
                .as_deref()
                .is_some_and(|r| r != "assistant")
        {
            return Err("probe.unsupported_choice");
        }
        self.content
            .push_str(choice.delta.content.as_deref().unwrap_or_default());
        for call in choice.delta.tool_calls {
            if call.index != 0 || call.kind.as_deref().is_some_and(|k| k != "function") {
                return Err("probe.unsupported_call");
            }
            self.has_call = true;
            if let Some(id) = call.id {
                if self.id.as_ref().is_some_and(|previous| previous != &id) {
                    return Err("probe.conflicting_call");
                }
                self.id = Some(id);
            }
            if let Some(function) = call.function {
                if let Some(name) = function.name {
                    if self.name.as_ref().is_some_and(|previous| previous != &name) {
                        return Err("probe.conflicting_call");
                    }
                    self.name = Some(name);
                }
                self.arguments
                    .push_str(function.arguments.as_deref().unwrap_or_default());
            }
        }
        self.finish_reason = choice.finish_reason;
        Ok(())
    }

    fn complete(self) -> Result<Completion, &'static str> {
        let calls = match (self.has_call, self.finish_reason.as_deref()) {
            (false, Some("stop")) if !self.content.is_empty() => vec![],
            (true, Some("tool_calls")) => {
                let id = self
                    .id
                    .filter(|s| !s.is_empty())
                    .ok_or("probe.invalid_call")?;
                if !matches!(
                    self.name.as_deref(),
                    Some("write_file" | "request_confirmation")
                ) || !serde_json::from_str::<Value>(&self.arguments).is_ok_and(|v| v.is_object())
                {
                    return Err("probe.invalid_call");
                }
                vec![ToolCall {
                    id,
                    name: self.name.ok_or("probe.invalid_call")?,
                    arguments: self.arguments,
                }]
            }
            _ => return Err("probe.unsupported_completion"),
        };
        Ok(Completion {
            content: self.content,
            tool_calls: calls,
            finish_reason: self.finish_reason,
        })
    }
}

pub(super) async fn read(response: reqwest::Response) -> Result<Completion, &'static str> {
    let mut remaining = MAX_STREAM_BYTES;
    let bytes = response.bytes_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        remaining = remaining
            .checked_sub(chunk.len())
            .ok_or_else(|| std::io::Error::other("stream limit"))?;
        Ok::<_, std::io::Error>(chunk)
    });
    let mut events = SseStream::from_bytes_stream(bytes);
    let mut attempt = Attempt::default();
    while let Some(event) = events.next().await {
        let Some(data) = event.map_err(|_| "probe.invalid_stream")?.data else {
            continue;
        };
        if data == "[DONE]" {
            return attempt.complete();
        }
        attempt.absorb(&data)?;
    }
    Err("probe.missing_terminal")
}
