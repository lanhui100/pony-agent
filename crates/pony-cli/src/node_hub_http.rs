//! P3-A：主控中心 `/v1/nodes/...` HTTP 端点（挂载于 `http_server.rs`，复用 Bearer 鉴权与请求体上限）。
//!
//! 暴露 9 条路由：
//! 1. `GET  /v1/nodes`
//! 2. `POST /v1/nodes`
//! 3. `POST /v1/nodes/{node_id}/heartbeat`
//! 4. `POST /v1/nodes/{node_id}/commands`
//! 5. `GET  /v1/nodes/{node_id}/commands`
//! 6. `POST /v1/nodes/{node_id}/results`
//! 7. `GET  /v1/nodes/{node_id}/results/{command_id}`
//! 8. `POST /v1/nodes/{node_id}/events`
//! 9. `GET  /v1/nodes/{node_id}/events`

use crate::http_server::{
    error_response, is_valid_identifier, json_response, method_not_allowed_response, query_param,
    read_json_body, ServerBody,
};
use crate::web_auth::AuthPrincipal;
use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use pony_agent_core::agent::star_node::{
    now_unix_ms, NodeCommand, NodeCommandResult, NodeEvent, NodeHeartbeatRequest,
    NodeRegisterRequest, StarNodeError, StarNodeHub, MAX_COMMAND_POLL_LIMIT, MAX_EVENT_BATCH_SIZE,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IngestEventsBody {
    events: Vec<NodeEvent>,
}

/// 处理所有 `/v1/nodes/...` 路由（调用方已完成 Bearer 鉴权）。
pub(crate) async fn handle_node_request(
    principal: &AuthPrincipal,
    method: Method,
    segments: &[&str],
    query: Option<&str>,
    req: Request<Incoming>,
    hub: &Arc<StarNodeHub>,
    max_body_bytes: usize,
) -> Response<ServerBody> {
    if !principal.can_manage_devices() {
        return error_response(
            StatusCode::FORBIDDEN,
            "forbidden_principal",
            "device tokens cannot access node hub management routes",
        );
    }

    match (method, segments) {
        (Method::GET, ["v1", "nodes"]) => {
            let nodes = hub.list_nodes(now_unix_ms());
            json_response(StatusCode::OK, &json!({ "nodes": nodes }))
        }
        (Method::POST, ["v1", "nodes"]) => {
            let body: NodeRegisterRequest = match read_json_body(req, max_body_bytes).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match hub.register_node(body, now_unix_ms()) {
                Ok(record) => json_response(StatusCode::OK, &json!({ "node": record })),
                Err(err) => map_star_node_error(err),
            }
        }
        (Method::POST, ["v1", "nodes", node_id, "heartbeat"]) => {
            if !is_valid_identifier(node_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_node_id",
                    "invalid node_id",
                );
            }
            let body: NodeHeartbeatRequest = match read_json_body(req, max_body_bytes).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match hub.heartbeat(node_id, body, now_unix_ms()) {
                Ok(record) => json_response(StatusCode::OK, &json!({ "node": record })),
                Err(err) => map_star_node_error(err),
            }
        }
        (Method::POST, ["v1", "nodes", node_id, "commands"]) => {
            if !is_valid_identifier(node_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_node_id",
                    "invalid node_id",
                );
            }
            let body: NodeCommand = match read_json_body(req, max_body_bytes).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match hub.enqueue_command(node_id, body, now_unix_ms()) {
                Ok(outcome) => {
                    let status = if outcome.duplicate {
                        StatusCode::OK
                    } else {
                        StatusCode::ACCEPTED
                    };
                    json_response(status, &json!(outcome))
                }
                Err(err) => map_star_node_error(err),
            }
        }
        (Method::GET, ["v1", "nodes", node_id, "commands"]) => {
            if !is_valid_identifier(node_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_node_id",
                    "invalid node_id",
                );
            }
            let limit = match parse_optional_usize(query, "limit", MAX_COMMAND_POLL_LIMIT) {
                Ok(v) => v,
                Err(msg) => {
                    return error_response(StatusCode::BAD_REQUEST, "invalid_query_param", msg)
                }
            };
            match hub.poll_commands(node_id, limit) {
                Ok(commands) => json_response(
                    StatusCode::OK,
                    &json!({ "nodeId": node_id, "commands": commands }),
                ),
                Err(err) => map_star_node_error(err),
            }
        }
        (Method::POST, ["v1", "nodes", node_id, "results"]) => {
            if !is_valid_identifier(node_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_node_id",
                    "invalid node_id",
                );
            }
            let body: NodeCommandResult = match read_json_body(req, max_body_bytes).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match hub.record_command_result(node_id, body, now_unix_ms()) {
                Ok(outcome) => json_response(StatusCode::OK, &json!(outcome)),
                Err(err) => map_star_node_error(err),
            }
        }
        (Method::GET, ["v1", "nodes", node_id, "results", command_id]) => {
            if !is_valid_identifier(node_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_node_id",
                    "invalid node_id",
                );
            }
            if !is_valid_identifier(command_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_command_id",
                    "invalid command_id",
                );
            }
            match hub.get_command_result(node_id, command_id) {
                Ok(result) => json_response(StatusCode::OK, &json!({ "result": result })),
                Err(err) => map_star_node_error(err),
            }
        }
        (Method::POST, ["v1", "nodes", node_id, "events"]) => {
            if !is_valid_identifier(node_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_node_id",
                    "invalid node_id",
                );
            }
            let body: IngestEventsBody = match read_json_body(req, max_body_bytes).await {
                Ok(v) => v,
                Err(resp) => return resp,
            };
            match hub.ingest_events(node_id, body.events, now_unix_ms()) {
                Ok(ack) => json_response(StatusCode::OK, &json!(ack)),
                Err(err) => map_star_node_error(err),
            }
        }
        (Method::GET, ["v1", "nodes", node_id, "events"]) => {
            if !is_valid_identifier(node_id) {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_node_id",
                    "invalid node_id",
                );
            }
            let after_seq = match parse_optional_u64(query, "after_seq", 0) {
                Ok(v) => v,
                Err(msg) => {
                    return error_response(StatusCode::BAD_REQUEST, "invalid_query_param", msg)
                }
            };
            let limit = match parse_optional_usize(query, "limit", MAX_EVENT_BATCH_SIZE) {
                Ok(v) => v,
                Err(msg) => {
                    return error_response(StatusCode::BAD_REQUEST, "invalid_query_param", msg)
                }
            };
            match hub.list_events(node_id, after_seq, limit) {
                Ok((acked_seq, events)) => json_response(
                    StatusCode::OK,
                    &json!({
                        "nodeId": node_id,
                        "ackedSeq": acked_seq,
                        "events": events,
                    }),
                ),
                Err(err) => map_star_node_error(err),
            }
        }
        (_, ["v1", "nodes"] | ["v1", "nodes", _, "commands" | "events"]) => {
            method_not_allowed_response("GET, POST")
        }
        (_, ["v1", "nodes", _, "heartbeat" | "results"]) => method_not_allowed_response("POST"),
        (_, ["v1", "nodes", _, "results", _]) => method_not_allowed_response("GET"),
        _ => error_response(StatusCode::NOT_FOUND, "not_found", "node route not found"),
    }
}

fn parse_optional_usize(
    query: Option<&str>,
    key: &str,
    default_val: usize,
) -> Result<usize, String> {
    match query_param(query, key) {
        Some(raw) => {
            let parsed = raw
                .parse::<usize>()
                .map_err(|_| format!("invalid integer query param `{key}`: `{raw}`"))?;
            if parsed == 0 {
                return Err(format!("query param `{key}` must be >= 1"));
            }
            Ok(parsed)
        }
        None => Ok(default_val),
    }
}

fn parse_optional_u64(
    query: Option<&str>,
    key: &str,
    default_val: u64,
) -> Result<u64, String> {
    match query_param(query, key) {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("invalid u64 query param `{key}`: `{raw}`")),
        None => Ok(default_val),
    }
}

fn map_star_node_error(err: StarNodeError) -> Response<ServerBody> {
    match err {
        StarNodeError::InvalidInput(msg) => error_response(StatusCode::BAD_REQUEST, "invalid_input", msg),
        StarNodeError::NotFound(msg) => error_response(StatusCode::NOT_FOUND, "not_found", msg),
        StarNodeError::CapacityExceeded(msg) => {
            error_response(StatusCode::TOO_MANY_REQUESTS, "capacity_exceeded", msg)
        }
    }
}
