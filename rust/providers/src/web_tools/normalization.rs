//! Argument validation and Tavily wire-data normalization matching
//! `src/core/tools/web/normalization.ts`.

use serde::Serialize;
use serde_json::{Map, Value, json};
use url::Url;

use crate::web_tools::tavily_client::truncate_chars;

pub(crate) fn parse_args(raw: &str) -> Result<Map<String, Value>, String> {
    let parsed: Value =
        serde_json::from_str(raw).map_err(|err| format!("Invalid tool arguments: {err}"))?;
    match parsed {
        Value::Object(map) => Ok(map),
        _ => Err("arguments must be a JSON object".into()),
    }
}

pub(crate) fn normalize_non_empty_string(
    value: Option<&Value>,
    message: &str,
) -> Result<String, String> {
    let Some(text) = value.and_then(Value::as_str) else {
        return Err(message.to_owned());
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(message.to_owned());
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn optional_string(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

pub(crate) fn normalize_url(value: Option<&Value>, tool_name: &str) -> Result<String, String> {
    let Some(raw) = value.and_then(Value::as_str) else {
        return Err(format!("{tool_name} requires a non-empty url string."));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{tool_name} requires a non-empty url string."));
    }
    let parsed = Url::parse(trimmed)
        .map_err(|_| format!("{tool_name} requires a valid URL, got \"{raw}\"."))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "{tool_name} supports only http:// or https:// URLs, got \"{}: \".",
            parsed.scheme()
        )
        .replace(": \".", ":\"."));
    }
    Ok(parsed.to_string())
}

pub(crate) fn normalize_urls(
    value: Option<&Value>,
    tool_name: &str,
    max: usize,
) -> Result<Vec<String>, String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Err(format!("{tool_name} requires at least one URL."));
    };
    if items.is_empty() {
        return Err(format!("{tool_name} requires at least one URL."));
    }
    items
        .iter()
        .take(max)
        .map(|item| normalize_url(Some(item), tool_name))
        .collect()
}

pub(crate) fn clamp_integer(value: Option<&Value>, fallback: i64, min: i64, max: i64) -> i64 {
    let Some(num) = value.and_then(Value::as_f64) else {
        return fallback;
    };
    if !num.is_finite() {
        return fallback;
    }
    (num.trunc() as i64).clamp(min, max)
}

pub(crate) fn enum_value<'a>(
    value: Option<&Value>,
    allowed: &[&'a str],
    fallback: &'a str,
) -> &'a str {
    optional_enum_value(value, allowed).unwrap_or(fallback)
}

pub(crate) fn optional_enum_value<'a>(
    value: Option<&Value>,
    allowed: &[&'a str],
) -> Option<&'a str> {
    let raw = value?.as_str()?;
    allowed.iter().copied().find(|candidate| *candidate == raw)
}

pub(crate) fn optional_date(value: Option<&Value>, label: &str) -> Result<Option<String>, String> {
    let Some(val) = value else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(text) = val.as_str() else {
        return Err(format!("{label} must use YYYY-MM-DD format."));
    };
    if text.is_empty() {
        return Ok(None);
    }
    let bytes = text.as_bytes();
    let valid = bytes.len() == 10
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit);
    if !valid {
        return Err(format!("{label} must use YYYY-MM-DD format."));
    }
    Ok(Some(text.to_owned()))
}

pub(crate) fn normalize_domains(value: Option<&Value>, max: usize) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let trimmed = item.as_str()?.trim();
            let without_scheme = trimmed
                .strip_prefix("https://")
                .or_else(|| trimmed.strip_prefix("http://"))
                .unwrap_or(trimmed);
            let domain = without_scheme
                .split_once('/')
                .map_or(without_scheme, |(host, _)| host);
            (!domain.is_empty()).then(|| domain.to_owned())
        })
        .take(max)
        .collect()
}

pub(crate) fn normalize_regex_list(value: Option<&Value>, max: usize) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let trimmed = item.as_str()?.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .take(max)
        .collect()
}

pub(crate) fn map_or_crawl_request(
    args: &Map<String, Value>,
    default_max_breadth: i64,
    default_limit: i64,
) -> Map<String, Value> {
    let max_breadth_cap = if default_max_breadth == 20 { 50 } else { 30 };
    let limit_cap = if default_limit == 20 { 100 } else { 30 };
    let instructions = optional_string(args.get("instructions"));
    let allowed_domains = normalize_regex_list(args.get("allowedDomains"), 10);
    let allowed_paths = normalize_regex_list(args.get("allowedPaths"), 10);

    let mut req = Map::new();
    req.insert(
        "max_depth".into(),
        json!(clamp_integer(args.get("maxDepth"), 1, 1, 3)),
    );
    req.insert(
        "max_breadth".into(),
        json!(clamp_integer(
            args.get("maxBreadth"),
            default_max_breadth,
            1,
            max_breadth_cap
        )),
    );
    req.insert(
        "limit".into(),
        json!(clamp_integer(
            args.get("limit"),
            default_limit,
            1,
            limit_cap
        )),
    );
    req.insert(
        "allow_external".into(),
        json!(args.get("allowExternal").and_then(Value::as_bool) == Some(true)),
    );
    if let Some(inst) = instructions {
        req.insert("instructions".into(), json!(inst));
    }
    if !allowed_domains.is_empty() {
        req.insert("select_domains".into(), json!(allowed_domains));
    }
    if !allowed_paths.is_empty() {
        req.insert("select_paths".into(), json!(allowed_paths));
    }
    req.insert("include_usage".into(), json!(false));
    req
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NormalizedSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
}

pub(crate) fn normalize_search_results(value: Option<&Value>) -> Vec<NormalizedSearchResult> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let url = obj
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())?;
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or(url);
            let snippet = obj
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let score = obj
                .get("score")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite());
            let published_at = obj
                .get("published_date")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(NormalizedSearchResult {
                title: title.to_owned(),
                url: url.to_owned(),
                snippet: snippet.to_owned(),
                score,
                published_at,
            })
        })
        .collect()
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NormalizedContentResult {
    pub url: String,
    pub content: String,
    pub truncated: bool,
}

pub(crate) fn normalize_extract_results(
    value: Option<&Value>,
    max_chars: usize,
) -> Vec<NormalizedContentResult> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut remaining = max_chars;
    let mut results = Vec::new();
    for item in items {
        if remaining == 0 {
            break;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let url = obj.get("url").and_then(Value::as_str).unwrap_or_default();
        let full_content = obj
            .get("raw_content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if url.is_empty() || full_content.is_empty() {
            continue;
        }
        let content = truncate_chars(full_content, remaining);
        let content_chars = content.chars().count();
        let truncated = content_chars < full_content.chars().count();
        results.push(NormalizedContentResult {
            url: url.to_owned(),
            content,
            truncated,
        });
        remaining = remaining.saturating_sub(content_chars);
    }
    results
}

pub(crate) fn normalize_url_list(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| item.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        .collect()
}

pub(crate) fn normalize_crawl_results(
    value: Option<&Value>,
    max_chars: usize,
) -> Vec<NormalizedContentResult> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut remaining = max_chars;
    let mut results = Vec::new();
    for item in items {
        if remaining == 0 {
            break;
        }
        let Some(obj) = item.as_object() else {
            continue;
        };
        let url = obj.get("url").and_then(Value::as_str).unwrap_or_default();
        if url.is_empty() {
            continue;
        }
        let full_content = obj
            .get("raw_content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = truncate_chars(full_content, remaining);
        let content_chars = content.chars().count();
        let truncated = content_chars < full_content.chars().count();
        results.push(NormalizedContentResult {
            url: url.to_owned(),
            content,
            truncated,
        });
        remaining = remaining.saturating_sub(content_chars);
    }
    results
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NormalizedSource {
    pub title: String,
    pub url: String,
}

pub(crate) fn normalize_sources(value: Option<&Value>) -> Vec<NormalizedSource> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let url = obj
                .get("url")
                .and_then(Value::as_str)
                .filter(|u| !u.is_empty())?;
            let title = obj
                .get("title")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .unwrap_or(url);
            Some(NormalizedSource {
                title: title.to_owned(),
                url: url.to_owned(),
            })
        })
        .collect()
}

pub(crate) fn normalize_failed_results(value: Option<&Value>) -> Option<String> {
    let items = value?.as_array()?;
    if items.is_empty() {
        return None;
    }
    let raw = serde_json::to_string(items).ok()?;
    Some(truncate_chars(&raw, 500))
}
