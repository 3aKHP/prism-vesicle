//! Tavily `web_search` tool execution matching `src/core/tools/web/search.ts`.

use reqwest::Method;
use serde_json::{Map, Value, json};
use vesicle_compact::ToolCall;

use crate::web_tools::{
    WebToolEvent, WebToolExecutionOptions, WebToolExecutionResult,
    normalization::{
        clamp_integer, enum_value, normalize_domains, normalize_non_empty_string,
        normalize_search_results, optional_date, optional_enum_value, optional_string, parse_args,
    },
    tavily_client::{
        TavilyHttpError, build_tavily_client, now_iso_timestamp, read_tavily_text,
        send_tavily_request, tavily_http_error, tavily_missing,
    },
};

pub async fn execute_web_search_tool(
    call: &ToolCall,
    options: &WebToolExecutionOptions<'_>,
) -> WebToolExecutionResult {
    let args = match parse_args(&call.arguments) {
        Ok(args) => args,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let query = match normalize_non_empty_string(
        args.get("query"),
        "web_search requires a non-empty query string.",
    ) {
        Ok(q) => q,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let max_results = clamp_integer(args.get("maxResults"), 5, 1, 10);
    let allowed_domains = normalize_domains(args.get("allowedDomains"), 10);
    let blocked_domains = normalize_domains(args.get("blockedDomains"), 10);
    let search_depth = enum_value(
        args.get("searchDepth"),
        &["basic", "advanced", "fast", "ultra-fast"],
        "basic",
    );
    let topic = enum_value(
        args.get("topic"),
        &["general", "news", "finance"],
        "general",
    );
    let time_range = optional_enum_value(args.get("timeRange"), &["day", "week", "month", "year"]);
    let start_date = match optional_date(args.get("startDate"), "startDate") {
        Ok(d) => d,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let end_date = match optional_date(args.get("endDate"), "endDate") {
        Ok(d) => d,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let country = optional_string(args.get("country"));

    let Some(api_key) = options.resolve_api_key() else {
        return tavily_missing(&call.id, &call.name, "search");
    };

    let client = match build_tavily_client(options.connect_timeout, options.request_timeout) {
        Ok(c) => c,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };

    let mut body = Map::new();
    body.insert("query".into(), json!(query));
    body.insert("search_depth".into(), json!(search_depth));
    body.insert("max_results".into(), json!(max_results));
    body.insert("topic".into(), json!(topic));
    body.insert("include_answer".into(), json!(false));
    body.insert("include_raw_content".into(), json!(false));
    body.insert("include_images".into(), json!(false));
    body.insert("include_image_descriptions".into(), json!(false));
    body.insert("include_favicon".into(), json!(false));
    if let Some(tr) = time_range {
        body.insert("time_range".into(), json!(tr));
    }
    if let Some(sd) = start_date {
        body.insert("start_date".into(), json!(sd));
    }
    if let Some(ed) = end_date {
        body.insert("end_date".into(), json!(ed));
    }
    if let Some(c) = country
        && topic == "general"
    {
        body.insert("country".into(), json!(c));
    }
    if !allowed_domains.is_empty() {
        body.insert("include_domains".into(), json!(allowed_domains));
    }
    if !blocked_domains.is_empty() {
        body.insert("exclude_domains".into(), json!(blocked_domains));
    }

    let url = format!("{}/search", options.base_url_trimmed());
    let response = match send_tavily_request(
        &client,
        Method::POST,
        &url,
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
        return match tavily_http_error("search", response, &api_key, options.cancel).await {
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
                format!("Invalid Tavily search response JSON: {err}"),
            );
        }
    };

    let results = normalize_search_results(payload.get("results"));
    let urls: Vec<String> = results.iter().map(|r| r.url.clone()).collect();
    let result_count = results.len();
    let content = json!({
        "query": query,
        "results": results,
        "fetchedAt": now_iso_timestamp(),
    })
    .to_string();

    WebToolExecutionResult::success(
        &call.id,
        &call.name,
        content,
        WebToolEvent::WebSearch {
            provider: "tavily".into(),
            query,
            result_count,
            urls,
        },
    )
}
