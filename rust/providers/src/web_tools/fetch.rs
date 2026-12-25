//! Tavily `web_fetch` (Extract) tool execution matching `src/core/tools/web/fetch.ts`.

use reqwest::Method;
use serde_json::{Map, Value, json};
use vesicle_compact::ToolCall;

use crate::web_tools::{
    WebToolEvent, WebToolExecutionOptions, WebToolExecutionResult,
    normalization::{
        clamp_integer, enum_value, normalize_extract_results, normalize_failed_results,
        normalize_urls, optional_string, parse_args,
    },
    tavily_client::{
        TavilyHttpError, build_tavily_client, now_iso_timestamp, read_tavily_text,
        send_tavily_request, tavily_http_error, tavily_missing,
    },
};

pub async fn execute_web_fetch_tool(
    call: &ToolCall,
    options: &WebToolExecutionOptions<'_>,
) -> WebToolExecutionResult {
    let args = match parse_args(&call.arguments) {
        Ok(args) => args,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let urls_val = args
        .get("urls")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| {
            args.get("url")
                .filter(|v| !v.is_null())
                .cloned()
                .map(|u| Value::Array(vec![u]))
        });
    let urls = match normalize_urls(urls_val.as_ref(), "web_fetch", 5) {
        Ok(urls) => urls,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let max_chars = clamp_integer(args.get("maxChars"), 6_000, 1, 12_000) as usize;
    let extract_depth = enum_value(args.get("extractDepth"), &["basic", "advanced"], "basic");
    let format = enum_value(args.get("format"), &["markdown", "text"], "markdown");
    let query = optional_string(args.get("query"));

    let Some(api_key) = options.resolve_api_key() else {
        return tavily_missing(&call.id, &call.name, "fetch");
    };

    let client = match build_tavily_client(options.connect_timeout, options.request_timeout) {
        Ok(c) => c,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };

    let mut body = Map::new();
    body.insert("urls".into(), json!(urls));
    body.insert("extract_depth".into(), json!(extract_depth));
    body.insert("include_images".into(), json!(false));
    body.insert("include_favicon".into(), json!(false));
    body.insert("format".into(), json!(format));
    body.insert("include_usage".into(), json!(false));
    if let Some(q) = query {
        body.insert("query".into(), json!(q));
    }

    let endpoint = format!("{}/extract", options.base_url_trimmed());
    let response = match send_tavily_request(
        &client,
        Method::POST,
        &endpoint,
        &api_key,
        Some(&Value::Object(body)),
        options.cancel,
    )
    .await
    {
        Ok(resp) => resp,
        Err(TavilyHttpError::Cancelled) => {
            return WebToolExecutionResult::cancelled(&call.id, &call.name);
        }
        Err(TavilyHttpError::Failed(msg)) => {
            return WebToolExecutionResult::failure(&call.id, &call.name, msg);
        }
    };

    if !response.status().is_success() {
        return match tavily_http_error("fetch", response, &api_key, options.cancel).await {
            Ok(msg) => WebToolExecutionResult::failure(&call.id, &call.name, msg),
            Err(TavilyHttpError::Cancelled) => {
                WebToolExecutionResult::cancelled(&call.id, &call.name)
            }
            Err(TavilyHttpError::Failed(msg)) => {
                WebToolExecutionResult::failure(&call.id, &call.name, msg)
            }
        };
    }

    let text = match read_tavily_text(response, &api_key, options.cancel).await {
        Ok(text) => text,
        Err(TavilyHttpError::Cancelled) => {
            return WebToolExecutionResult::cancelled(&call.id, &call.name);
        }
        Err(TavilyHttpError::Failed(msg)) => {
            return WebToolExecutionResult::failure(&call.id, &call.name, msg);
        }
    };

    let payload: Value = match serde_json::from_str(&text) {
        Ok(val) => val,
        Err(err) => {
            return WebToolExecutionResult::failure(
                &call.id,
                &call.name,
                format!("Invalid Tavily fetch response JSON: {err}"),
            );
        }
    };

    let results = normalize_extract_results(payload.get("results"), max_chars);
    if results.is_empty() {
        let failed = normalize_failed_results(payload.get("failed_results"));
        let msg = match failed {
            Some(detail) => format!("Tavily fetch returned no content: {detail}"),
            None => "Tavily fetch returned no content.".to_owned(),
        };
        return WebToolExecutionResult::failure(&call.id, &call.name, msg);
    }

    let truncated = results.iter().any(|r| r.truncated);
    let chars: usize = results.iter().map(|r| r.content.chars().count()).sum();
    let result_urls: Vec<String> = results.iter().map(|r| r.url.clone()).collect();
    let content = json!({
        "results": results,
        "truncated": truncated,
        "fetchedAt": now_iso_timestamp(),
    })
    .to_string();

    WebToolExecutionResult::success(
        &call.id,
        &call.name,
        content,
        WebToolEvent::WebFetch {
            provider: "tavily".into(),
            urls: result_urls,
            chars,
            truncated,
        },
    )
}
