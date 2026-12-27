//! Stateless Streamable HTTP MCP; memory tools and agent-neutral processing.
use crate::recall_timings::{self, Count, RecallTimings, Stage};
use crate::{AppState, CAPTURE_BYTES, RecallRequest, blocking, parse};
use axum::{
    Json,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use memento_core::{Error, Result};
use memento_domain::{dto, processing};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
const LATEST: &str = "2026-07-28";
const INSTRUCTIONS: &str = "Routine capture and passive recall belong to the harness. Use recall(deep) when passive \
    context is insufficient; cite memory ids. Remember only explicit saves. Every assertion \
    cites an exact source episode quote. Correct beliefs with one atomic supersede; history \
    explains when, why, and evidence. Reuse command_id only when retrying the identical \
    command. Tools cannot approve sensitive changes or forget data.";
pub async fn redirect(request: Request) -> Response {
    let location = match request.uri().query() {
        Some(query) => format!("/mcp/?{query}"),
        None => "/mcp/".into(),
    };
    (StatusCode::TEMPORARY_REDIRECT, [("location", location)]).into_response()
}
fn trusted_host(state: &AppState, host: &str) -> bool {
    let Some((name, port)) = crate::host_parts(host) else {
        return false;
    };
    if state.allowed_hosts.is_empty() {
        return crate::LOOPBACK.contains(&name.as_str());
    }
    crate::allowed_host(&state.allowed_hosts, &name, port)
}

pub fn admit(
    state: &AppState,
    headers: &HeaderMap,
    post: bool,
) -> std::result::Result<(), StatusCode> {
    if !crate::single_host(headers).is_some_and(|host| trusted_host(state, host)) {
        return Err(StatusCode::MISDIRECTED_REQUEST);
    }
    // Every Origin value must pass MCP's stricter rule, not only the first one.
    for origin in headers.get_all("origin") {
        let origin = origin.to_str().map_err(|_| StatusCode::FORBIDDEN)?;
        let host = origin
            .strip_prefix("https://")
            .or_else(|| origin.strip_prefix("http://"))
            .ok_or(StatusCode::FORBIDDEN)?;
        if !trusted_host(state, host) {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    // Host and Origin first, so a refused caller learns nothing from body validation.
    if post
        && !headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}
/// Host/Origin refusals are never cached, like router-wide admission.
fn refuse(status: StatusCode) -> Response {
    if matches!(
        status,
        StatusCode::MISDIRECTED_REQUEST | StatusCode::FORBIDDEN
    ) {
        (status, [("cache-control", "no-store")]).into_response()
    } else {
        status.into_response()
    }
}
pub async fn unsupported(State(state): State<AppState>, request: Request) -> Response {
    match admit(&state, request.headers(), false) {
        Err(status) => refuse(status),
        Ok(()) => (StatusCode::METHOD_NOT_ALLOWED, Json(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32000,"message":"Method not allowed"}}))).into_response(),
    }
}
fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
pub async fn request(State(state): State<AppState>, request: Request) -> Response {
    if let Err(status) = admit(&state, request.headers(), true) {
        return refuse(status);
    }
    let accept = request
        .headers()
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !accept.contains("application/json") || !accept.contains("text/event-stream") {
        return (
            StatusCode::NOT_ACCEPTABLE,
            Json(rpc_error(
                Value::Null,
                -32600,
                "Accept must include application/json and text/event-stream",
            )),
        )
            .into_response();
    }
    let bytes = match to_bytes(request.into_body(), CAPTURE_BYTES).await {
        Ok(v) => v,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let request: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(rpc_error(Value::Null, -32700, "Parse error")),
            )
                .into_response();
        }
    };
    let Some(object) = request.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(rpc_error(Value::Null, -32600, "Invalid request")),
        )
            .into_response();
    };
    let id = object.get("id").cloned();
    let method = object.get("method").and_then(Value::as_str);
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") || method.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(rpc_error(
                id.unwrap_or(Value::Null),
                -32600,
                "Invalid request",
            )),
        )
            .into_response();
    }
    if id.is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = id.unwrap();
    let params = object.get("params").cloned().unwrap_or(json!({}));
    let method = method.unwrap();
    let result = match method {
        "initialize" => {
            let requested = params["protocolVersion"].as_str().unwrap_or(LATEST);
            let version = if [
                "2024-11-05",
                "2025-03-26",
                "2025-06-18",
                "2025-11-25",
                LATEST,
            ]
            .contains(&requested)
            {
                requested
            } else {
                LATEST
            };
            json!({
                "protocolVersion":version,
                "capabilities":{"tools":{"listChanged":false}},
                "serverInfo":{"name":"Memento","version":env!("CARGO_PKG_VERSION")},
                "instructions":INSTRUCTIONS
            })
        }
        "ping" => json!({}),
        "tools/list" => {
            let mut tools: Vec<Value> = serde_json::from_str(include_str!("protocol-tools.json"))
                .expect("frozen public tool schemas");
            if crate::raw_search::enabled()
                && let Some(recall) = tools.iter_mut().find(|t| t["name"] == "recall")
            {
                let description = recall["description"].as_str().unwrap();
                recall["description"] = json!(format!(
                    "{description}\nUse tools:\"exact phrase\" for commands and outputs, newest first, with whole words and optional since or source."
                ));
            }
            json!({"tools":tools})
        }
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return Json(rpc_error(id, -32602, "Invalid tool name")).into_response();
            };
            let name = name.to_owned();
            let processing_tool = name == "work";
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            let queued = Instant::now();
            let admission = (name == "recall").then(|| state.explicit_recall.clone());
            let apply = move || {
                let _recalling = (name == "recall").then(|| state.status_counts.recalling());
                call(&state, &name, arguments, queued)
            };
            let result = if admission.is_some() {
                crate::recall_blocking(admission, queued + Duration::from_secs(30), apply).await
            } else {
                blocking(apply).await
            };
            match result {
                Ok((mut value, text)) => {
                    if processing_tool {
                        processing_view(&mut value);
                        json!({
                            "content": [{"type":"text","text":serde_json::to_string(&value).unwrap()}],
                            "isError":false
                        })
                    } else {
                        json!({
                            "content":[{"type":"text","text":text}],
                            "structuredContent":value,
                            "isError":false
                        })
                    }
                }
                Err(error) => {
                    json!({"content":[{"type":"text","text":error.0.to_string()}],"isError":true})
                }
            }
        }
        _ => return Json(rpc_error(id, -32601, "Method not found")).into_response(),
    };
    let mut response = Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
    response.headers_mut().insert(
        "cache-control",
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}
/// Native clients have different output caps. MCP exposes lossless read pages;
/// the shared HTTP API still returns a complete packet in one request.
fn processing_view(value: &mut Value) {
    if let Some(work) = value["work"].as_array_mut() {
        for item in work {
            let id = item["id"].clone();
            let owner = item["owner"].clone();
            for key in ["input", "instruction", "schema"] {
                item.as_object_mut().unwrap().remove(key);
            }
            item["read"] = json!({"id":id,"owner":owner,"after":0,"limit":2000});
            item["policy"] = json!({"policy":item["kind"]});
        }
    }
    if let Some(next) = value.get_mut("next").filter(|next| next.is_object()) {
        processing_view(next);
    }
    if value.get("policies").is_some() {
        value.as_object_mut().unwrap().remove("policies");
        value["policy_pages"] =
            json!({"extract":{"policy":"extract"},"consolidate":{"policy":"consolidate"}});
    }
    while serde_json::to_vec(value).unwrap().len() > 16_000
        && value["items"]
            .as_array()
            .is_some_and(|items| items.len() > 1)
    {
        value["items"].as_array_mut().unwrap().pop();
        value["next"] = value["items"].as_array().unwrap().last().unwrap()["position"].clone();
    }
    if serde_json::to_vec(value).unwrap().len() > 16_000 && value.get("result").is_some() {
        value.as_object_mut().unwrap().remove("result");
        value["result_omitted"] = json!(true);
        value["result_transport"] = json!("Use HTTP work/status for the complete committed result");
    }
}
fn omit_empty(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, value)| value != "")
                .map(|(key, value)| (key, omit_empty(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.into_iter().map(omit_empty).collect()),
        other => other,
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecallArgs {
    #[serde(default)]
    query: String,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default = "limit")]
    limit: usize,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    memory_since: Option<String>,
    #[serde(default)]
    memory_until: Option<String>,
}
fn limit() -> usize {
    10
}
fn optional(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}
fn call(state: &AppState, name: &str, arguments: Value, queued: Instant) -> Result<(Value, String)> {
    let value = match name {
        "work" => state
            .processing
            .work(parse::<processing::Work>(arguments)?)?,
        "recall" => {
            let args: RecallArgs = parse(arguments)?;
            let since = optional(args.since);
            if let Some(since) = since.as_deref() {
                memento_core::utc_time(since)?;
            }
            let request = RecallRequest {
                query: args.query,
                effort: optional(args.effort).unwrap_or_else(|| "normal".into()),
                limit: args.limit,
                scope: optional(args.scope),
                since,
                source: optional(args.source),
                memory_since: optional(args.memory_since),
                memory_until: optional(args.memory_until),
                automatic: false,
                context: String::new(),
                early: false,
                explain: false,
                searched: None,
            };
            let period = request.memory_since.is_some() || request.memory_until.is_some();
            let timings = RecallTimings::default();
            timings.lap(Stage::Queue, queued);
            timings.count(Count::QueryChars, request.query.chars().count());
            let memories =
                state.recall_memories_timed(&request, queued + Duration::from_secs(30), &timings);
            timings.count(Count::Returned, memories.as_ref().map_or(0, Vec::len));
            let mut outcome =
                timings.json_outcome(&request, queued.elapsed(), memories.as_ref().err());
            outcome["transport"] = json!("mcp");
            recall_timings::log(&outcome, memories.is_ok());
            let memories = memories?;
            let lines = memories
                .iter()
                .map(|item| {
                    // Period results also show the source date the filter used.
                    let dated = item["source_occurred_at"]
                        .as_str()
                        .filter(|_| period)
                        .map(|at| format!(" | source {at}"))
                        .unwrap_or_default();
                    // A cut summary says so; history(id) returns the complete assertion.
                    let cut = if item["text_truncated"] == true {
                        " [truncated]"
                    } else {
                        ""
                    };
                    format!(
                        "{} | {} | {}{cut} | {:.3}{dated}",
                        item["id"].as_str().unwrap_or(""),
                        item["type"].as_str().unwrap_or(""),
                        item["text"]
                            .as_str()
                            .unwrap_or("")
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(240)
                            .collect::<String>(),
                        item["score"].as_f64().unwrap_or(0.)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut value = json!({"memories":memories});
            let mut text = if lines.is_empty() {
                "No matching memories.".into()
            } else {
                lines
            };
            // A knowingly partial result says so, in the fields HTTP uses and in words.
            if let Some(class) = timings.incomplete_class() {
                value["recall_status"] = json!(timings.status());
                value["recall_failure"] = json!(class);
                if timings.status() == "raw_incomplete" {
                    text.push_str("\nPartial result: raw search timed out. Try a longer phrase or a later since.");
                } else if timings.status() == "index_behind" {
                    text.push_str("\nPartial result: the search index is catching up. Recent changes may be missing. Repeat the search in a few seconds.");
                }
                if timings.archive_missing() {
                    text.push_str(
                        "\nPartial result: the archive of older conversations was not searched in \
                         full, so something may be missing.",
                    );
                    if request.effort != "deep" {
                        text.push_str(" Ask with effort=deep for the full search.");
                    }
                }
            }
            if let Some(count) = state.late_messages.count() {
                value["late_messages"] = json!(count);
                text.push_str(&format!(
                    "\nDelivery is behind: {count} messages older than two minutes are still on \
                     their way here and cannot be found yet."
                ));
            }
            return Ok((value, text));
        }
        "remember" => {
            let mut outer = arguments
                .as_object()
                .cloned()
                .ok_or(Error::Validation("Invalid tool arguments"))?;
            let command = omit_empty(
                outer
                    .remove("command")
                    .ok_or(Error::Validation("Missing command"))?,
            );
            if !outer.is_empty() {
                return Err(Error::Validation("Invalid tool arguments"));
            }
            if command.get("sha256").is_some() {
                state.submit_media(command)?
            } else {
                state.graph.remember(parse(command)?)?
            }
        }
        "link" | "supersede" | "reconcile" => {
            let mut outer = arguments
                .as_object()
                .cloned()
                .ok_or(Error::Validation("Invalid tool arguments"))?;
            let command = omit_empty(
                outer
                    .remove("command")
                    .ok_or(Error::Validation("Missing command"))?,
            );
            if !outer.is_empty() {
                return Err(Error::Validation("Invalid tool arguments"));
            }
            if name == "link" {
                state.graph.link(parse::<dto::Link>(command)?)?
            } else if name == "reconcile" {
                state.graph.reconcile(parse::<dto::Reconcile>(command)?)?
            } else {
                state.graph.supersede(parse::<dto::Supersede>(command)?)?
            }
        }
        "history" => {
            let id = arguments["id"]
                .as_str()
                .ok_or(Error::Validation("Memory identifier is required"))?;
            if arguments.as_object().is_none_or(|v| v.len() != 1) {
                return Err(Error::Validation("Invalid tool arguments"));
            }
            let _leases = state.prefetch_episode(id)?;
            let versions = state.graph.history(id)?;
            if versions.is_empty() {
                return Err(Error::Validation("Node not found"));
            }
            return Ok((
                json!({"result":versions}),
                serde_json::to_string(&versions)?,
            ));
        }
        "loop" => {
            let mut command = omit_empty(arguments);
            if let Some(fields) = command.as_object_mut() {
                if fields.get("evidence").is_some_and(Value::is_null) {
                    fields.remove("evidence");
                }
            }
            state.graph.loop_command(parse::<dto::Loop>(command)?)?
        }
        _ => return Err(Error::Validation("Unknown memory tool")),
    };
    let text = serde_json::to_string(&value)?;
    Ok((value, text))
}
