//! Gemini `generateContent` wire types and the dataless-part invariant.

use serde::Deserialize;
use serde_json::{Map, Value};

/// Single owner of the degenerate-part rule (exact parity with `src/providers/gemini-generate-content/types.ts`).
/// Drops signature-less parts whose only keys are `text`/`thought` with empty or absent text
/// (e.g., `{}`, `{"text":""}`, `{"text":"","thought":true}`, `{"thought":true}`), while keeping
/// any part carrying a `thoughtSignature` string, non-empty text, or any other data field verbatim.
pub fn is_dataless_gemini_part(part: &Value) -> bool {
    let Some(object) = part.as_object() else {
        return true;
    };
    if object
        .get("thoughtSignature")
        .and_then(Value::as_str)
        .is_some()
    {
        return false;
    }
    if object
        .get("text")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.is_empty())
    {
        return false;
    }
    object.keys().all(|key| key == "text" || key == "thought")
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiResponse {
    pub candidates: Option<Vec<GeminiCandidate>>,
    pub usage_metadata: Option<GeminiUsageMetadata>,
    pub error: Option<GeminiErrorBody>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiCandidate {
    pub content: Option<GeminiCandidateContent>,
    pub finish_reason: Option<String>,
    pub grounding_metadata: Option<GeminiGroundingMetadata>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GeminiCandidateContent {
    pub parts: Option<Vec<Value>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiGroundingMetadata {
    pub web_search_queries: Option<Vec<Value>>,
    pub web_support_queries: Option<Vec<Value>>,
    pub grounding_chunks: Option<Vec<GeminiGroundingChunk>>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GeminiGroundingChunk {
    pub web: Option<GeminiGroundingWeb>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GeminiGroundingWeb {
    pub uri: Option<String>,
    pub title: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiUsageMetadata {
    pub prompt_token_count: Option<f64>,
    pub candidates_token_count: Option<f64>,
    pub total_token_count: Option<f64>,
    pub cached_content_token_count: Option<f64>,
    pub thoughts_token_count: Option<f64>,
    pub tool_use_prompt_token_count: Option<f64>,
    pub prompt_tokens_details: Option<Value>,
    pub cache_tokens_details: Option<Value>,
    pub candidates_tokens_details: Option<Value>,
    pub tool_use_prompt_tokens_details: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GeminiErrorBody {
    pub message: Option<String>,
}

pub fn normalize_gemini_part(part: &Value, index: usize) -> Value {
    let Some(object) = part.as_object() else {
        return part.clone();
    };
    let Some(call) = object.get("functionCall").and_then(Value::as_object) else {
        return part.clone();
    };
    let has_id = call
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty());
    if has_id {
        return part.clone();
    }
    let mut updated_call: Map<String, Value> = call.clone();
    updated_call.insert(
        "id".into(),
        Value::String(format!("gemini_tool_{}", index + 1)),
    );
    let mut updated_part = object.clone();
    updated_part.insert("functionCall".into(), Value::Object(updated_call));
    Value::Object(updated_part)
}
