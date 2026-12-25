//! Tavily `web_map` and `web_crawl` tool execution matching `src/core/tools/web/map-crawl.ts`.

use reqwest::Method;
use serde_json::{Map, Value, json};
use vesicle_compact::ToolCall;

use crate::web_tools::{
    WebToolEvent, WebToolExecutionOptions, WebToolExecutionResult,
    normalization::{
        clamp_integer, enum_value, map_or_crawl_request, normalize_crawl_results, normalize_url,
        normalize_url_list, parse_args,
    },
    tavily_client::{
        TavilyHttpError, build_tavily_client, now_iso_timestamp, read_tavily_text,
        send_tavily_request, tavily_http_error, tavily_missing,
    },
};

pub async fn execute_web_map_tool(
    call: &ToolCall,
    options: &WebToolExecutionOptions<'_>,
) -> WebToolExecutionResult {
    let args = match parse_args(&call.arguments) {
        Ok(args) => args,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let url = match normalize_url(args.get("url"), "web_map") {
        Ok(u) => u,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let req_fields = map_or_crawl_request(&args, 20, 20);

    let Some(api_key) = options.resolve_api_key() else {
        return tavily_missing(&call.id, &call.name, "map");
    };

    let client = match build_tavily_client(options.connect_timeout, options.request_timeout) {
        Ok(c) => c,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };

    let mut body = Map::new();
    body.insert("url".into(), json!(url));
    body.extend(req_fields);

    let endpoint = format!("{}/map", options.base_url_trimmed());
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
        return match tavily_http_error("map", response, &api_key, options.cancel).await {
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
                format!("Invalid Tavily map response JSON: {err}"),
            );
        }
    };

    let urls = normalize_url_list(payload.get("results"));
    let result_count = urls.len();
    let content = json!({
        "url": url,
        "results": urls,
        "fetchedAt": now_iso_timestamp(),
    })
    .to_string();

    WebToolExecutionResult::success(
        &call.id,
        &call.name,
        content,
        WebToolEvent::WebMap {
            provider: "tavily".into(),
            url,
            result_count,
            urls,
        },
    )
}

pub async fn execute_web_crawl_tool(
    call: &ToolCall,
    options: &WebToolExecutionOptions<'_>,
) -> WebToolExecutionResult {
    let args = match parse_args(&call.arguments) {
        Ok(args) => args,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let url = match normalize_url(args.get("url"), "web_crawl") {
        Ok(u) => u,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let max_chars = clamp_integer(args.get("maxChars"), 12_000, 1, 30_000) as usize;
    let extract_depth = enum_value(args.get("extractDepth"), &["basic", "advanced"], "basic");
    let format = enum_value(args.get("format"), &["markdown", "text"], "markdown");
    let req_fields = map_or_crawl_request(&args, 10, 10);

    let Some(api_key) = options.resolve_api_key() else {
        return tavily_missing(&call.id, &call.name, "crawl");
    };

    let client = match build_tavily_client(options.connect_timeout, options.request_timeout) {
        Ok(c) => c,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };

    let mut body = Map::new();
    body.insert("url".into(), json!(url));
    body.extend(req_fields);
    body.insert("extract_depth".into(), json!(extract_depth));
    body.insert("include_images".into(), json!(false));
    body.insert("include_favicon".into(), json!(false));
    body.insert("format".into(), json!(format));
    body.insert("include_usage".into(), json!(false));

    let endpoint = format!("{}/crawl", options.base_url_trimmed());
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
        return match tavily_http_error("crawl", response, &api_key, options.cancel).await {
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
                format!("Invalid Tavily crawl response JSON: {err}"),
            );
        }
    };

    let results = normalize_crawl_results(payload.get("results"), max_chars);
    let truncated = results.iter().any(|r| r.truncated);
    let chars: usize = results.iter().map(|r| r.content.chars().count()).sum();
    let page_count = results.len();
    let result_urls: Vec<String> = results.iter().map(|r| r.url.clone()).collect();
    let content = json!({
        "url": url,
        "results": results,
        "truncated": truncated,
        "fetchedAt": now_iso_timestamp(),
    })
    .to_string();

    WebToolExecutionResult::success(
        &call.id,
        &call.name,
        content,
        WebToolEvent::WebCrawl {
            provider: "tavily".into(),
            url,
            page_count,
            urls: result_urls,
            chars,
            truncated,
        },
    )
}
