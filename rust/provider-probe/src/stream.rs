use crate::completion::{Completion, ToolCall};
use serde::Deserialize;
use serde_json::Value;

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
                    .filter(|id| ToolCall::valid_id(id))
                    .ok_or("probe.invalid_call")?;
                let name = self
                    .name
                    .filter(|name| !name.trim().is_empty())
                    .ok_or("probe.invalid_call")?;
                if !serde_json::from_str::<Value>(&self.arguments).is_ok_and(|v| v.is_object()) {
                    return Err("probe.invalid_call");
                }
                vec![ToolCall {
                    id,
                    name,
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

pub(super) async fn read(mut response: reqwest::Response) -> Result<Completion, &'static str> {
    let mut attempt = Attempt::default();
    let mut sse = crate::sse::Decoder::default();
    while let Some(chunk) = response.chunk().await.map_err(|_| "probe.invalid_stream")? {
        if sse.push(&chunk, |data| {
            if data == "[DONE]" {
                return Ok(true);
            }
            attempt.absorb(data)?;
            Ok(false)
        })? {
            return attempt.complete();
        }
    }
    Err("probe.missing_terminal")
}
