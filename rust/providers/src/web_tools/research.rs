//! Tavily `web_research` queued polling tool execution matching
//! `src/core/tools/web/research.ts`.

use std::time::{Duration, Instant};

use reqwest::Method;
use serde_json::{Map, Value, json};
use vesicle_compact::ToolCall;

use crate::{
    types::CancelToken,
    web_tools::{
        WebToolEvent, WebToolExecutionOptions, WebToolExecutionResult,
        normalization::{
            clamp_integer, enum_value, normalize_domains, normalize_non_empty_string,
            normalize_sources, parse_args,
        },
        tavily_client::{
            TavilyHttpError, build_tavily_client, now_iso_timestamp, percent_encode_path_segment,
            read_tavily_text, send_tavily_request, tavily_http_error, tavily_missing,
            truncate_chars,
        },
    },
};

pub async fn execute_web_research_tool(
    call: &ToolCall,
    options: &WebToolExecutionOptions<'_>,
) -> WebToolExecutionResult {
    let args = match parse_args(&call.arguments) {
        Ok(args) => args,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let input = match normalize_non_empty_string(
        args.get("input"),
        "web_research requires a non-empty input string.",
    ) {
        Ok(i) => i,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };
    let model = enum_value(args.get("model"), &["mini", "pro", "auto"], "mini");
    let citation_format = enum_value(
        args.get("citationFormat"),
        &["numbered", "mla", "apa", "chicago"],
        "numbered",
    );
    let output_length = enum_value(
        args.get("outputLength"),
        &["short", "standard", "long"],
        "standard",
    );
    let include_domains = normalize_domains(args.get("includeDomains"), 20);
    let exclude_domains = normalize_domains(args.get("excludeDomains"), 20);
    let max_chars = clamp_integer(args.get("maxChars"), 12_000, 1, 30_000) as usize;
    let timeout_secs = clamp_integer(args.get("timeoutSeconds"), 45, 5, 120) as u64;
    let total_timeout = options
        .research_timeout_override
        .unwrap_or_else(|| Duration::from_secs(timeout_secs));
    let poll_interval = options.research_poll_interval;

    let Some(api_key) = options.resolve_api_key() else {
        return tavily_missing(&call.id, &call.name, "research");
    };

    let client = match build_tavily_client(options.connect_timeout, options.request_timeout) {
        Ok(c) => c,
        Err(msg) => return WebToolExecutionResult::failure(&call.id, &call.name, msg),
    };

    let mut body = Map::new();
    body.insert("input".into(), json!(input));
    body.insert("model".into(), json!(model));
    body.insert("stream".into(), json!(false));
    body.insert("citation_format".into(), json!(citation_format));
    body.insert("output_length".into(), json!(output_length));
    if !include_domains.is_empty() {
        body.insert("include_domains".into(), json!(include_domains));
    }
    if !exclude_domains.is_empty() {
        body.insert("exclude_domains".into(), json!(exclude_domains));
    }

    let base = options.base_url_trimmed();
    let queue_url = format!("{base}/research");
    let queued_response = match send_tavily_request(
        &client,
        Method::POST,
        &queue_url,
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

    if !queued_response.status().is_success() {
        return match tavily_http_error("research", queued_response, &api_key, options.cancel).await
        {
            Ok(msg) => WebToolExecutionResult::failure(&call.id, &call.name, msg),
            Err(TavilyHttpError::Cancelled) => {
                WebToolExecutionResult::cancelled(&call.id, &call.name)
            }
            Err(TavilyHttpError::Failed(msg)) => {
                WebToolExecutionResult::failure(&call.id, &call.name, msg)
            }
        };
    }

    let queued_text = match read_tavily_text(queued_response, &api_key, options.cancel).await {
        Ok(text) => text,
        Err(TavilyHttpError::Cancelled) => {
            return WebToolExecutionResult::cancelled(&call.id, &call.name);
        }
        Err(TavilyHttpError::Failed(msg)) => {
            return WebToolExecutionResult::failure(&call.id, &call.name, msg);
        }
    };
    let queued_payload: Value = match serde_json::from_str(&queued_text) {
        Ok(val) => val,
        Err(err) => {
            return WebToolExecutionResult::failure(
                &call.id,
                &call.name,
                format!("Invalid Tavily research response JSON: {err}"),
            );
        }
    };
    let Some(request_id) = queued_payload
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return WebToolExecutionResult::failure(
            &call.id,
            &call.name,
            "Tavily research did not return a request_id.",
        );
    };

    let poll_url = format!(
        "{base}/research/{}",
        percent_encode_path_segment(&request_id)
    );
    let deadline = Instant::now() + total_timeout;
    const MAX_RESEARCH_POLLS: usize = 1_000;

    for _ in 0..MAX_RESEARCH_POLLS {
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        if options.cancel.is_some_and(CancelToken::is_cancelled) {
            return WebToolExecutionResult::cancelled(&call.id, &call.name);
        }
        let result_response = match tokio::time::timeout(
            remaining,
            send_tavily_request(
                &client,
                Method::GET,
                &poll_url,
                &api_key,
                None,
                options.cancel,
            ),
        )
        .await
        {
            Ok(Ok(resp)) => resp,
            Ok(Err(TavilyHttpError::Cancelled)) => {
                return WebToolExecutionResult::cancelled(&call.id, &call.name);
            }
            Ok(Err(TavilyHttpError::Failed(msg))) => {
                return WebToolExecutionResult::failure(&call.id, &call.name, msg);
            }
            Err(_) => break,
        };

        if result_response.status().as_u16() == 202 {
            let Some(sleep_remaining) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                break;
            };
            if sleep_or_cancel(poll_interval.min(sleep_remaining), options.cancel).await {
                return WebToolExecutionResult::cancelled(&call.id, &call.name);
            }
            continue;
        }
        if !result_response.status().is_success() {
            let Some(err_remaining) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                break;
            };
            return match tokio::time::timeout(
                err_remaining,
                tavily_http_error("research", result_response, &api_key, options.cancel),
            )
            .await
            {
                Ok(Ok(msg)) => WebToolExecutionResult::failure(&call.id, &call.name, msg),
                Ok(Err(TavilyHttpError::Cancelled)) => {
                    WebToolExecutionResult::cancelled(&call.id, &call.name)
                }
                Ok(Err(TavilyHttpError::Failed(msg))) => {
                    WebToolExecutionResult::failure(&call.id, &call.name, msg)
                }
                Err(_) => break,
            };
        }

        let Some(read_remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            break;
        };
        let poll_text = match tokio::time::timeout(
            read_remaining,
            read_tavily_text(result_response, &api_key, options.cancel),
        )
        .await
        {
            Ok(Ok(text)) => text,
            Ok(Err(TavilyHttpError::Cancelled)) => {
                return WebToolExecutionResult::cancelled(&call.id, &call.name);
            }
            Ok(Err(TavilyHttpError::Failed(msg))) => {
                return WebToolExecutionResult::failure(&call.id, &call.name, msg);
            }
            Err(_) => break,
        };
        let payload: Value = match serde_json::from_str(&poll_text) {
            Ok(val) => val,
            Err(err) => {
                return WebToolExecutionResult::failure(
                    &call.id,
                    &call.name,
                    format!("Invalid Tavily research response JSON: {err}"),
                );
            }
        };
        let status = payload
            .get("status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if status == Some("failed") {
            return WebToolExecutionResult::failure(
                &call.id,
                &call.name,
                format!("Tavily research failed for request {request_id}."),
            );
        }
        if status != Some("completed") {
            let Some(sleep_remaining) = deadline
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
            else {
                break;
            };
            if sleep_or_cancel(poll_interval.min(sleep_remaining), options.cancel).await {
                return WebToolExecutionResult::cancelled(&call.id, &call.name);
            }
            continue;
        }

        let full_content = match payload.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        };
        let report = truncate_chars(&full_content, max_chars);
        let report_chars = report.chars().count();
        let truncated = report_chars < full_content.chars().count();
        let sources = normalize_sources(payload.get("sources"));
        let source_count = sources.len();
        let urls: Vec<String> = sources.iter().map(|s| s.url.clone()).collect();
        let content = json!({
            "requestId": request_id,
            "input": input,
            "report": report,
            "sources": sources,
            "truncated": truncated,
            "fetchedAt": now_iso_timestamp(),
        })
        .to_string();

        return WebToolExecutionResult::success(
            &call.id,
            &call.name,
            content,
            WebToolEvent::WebResearch {
                provider: "tavily".into(),
                input,
                request_id,
                source_count,
                urls,
                chars: report_chars,
                truncated,
            },
        );
    }

    WebToolExecutionResult::failure(
        &call.id,
        &call.name,
        format!(
            "Tavily research timed out after {}s. Request id: {request_id}.",
            total_timeout.as_secs()
        ),
    )
}

async fn sleep_or_cancel(duration: Duration, cancel: Option<&CancelToken>) -> bool {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return true;
    }
    match cancel {
        Some(token) => {
            tokio::select! {
                biased;
                _ = token.cancelled() => true,
                _ = tokio::time::sleep(duration) => false,
            }
        }
        None => {
            tokio::time::sleep(duration).await;
            false
        }
    }
}
