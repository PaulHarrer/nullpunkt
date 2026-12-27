//! Hand-rolled MCP JSON-RPC 2.0 server (no MCP SDK crate).
//!
//! Supported methods: `initialize`, `ping`, `tools/list`, `tools/call`.
//! Messages without an `id` are notifications and never produce a response.
//! Batches are rejected with -32600; malformed JSON with -32700 and `id: null`.
//! Tool-level failures are returned as `{ isError: true }` tool results, not
//! JSON-RPC errors.

use std::time::Instant;

use serde_json::{Map, Value, json};

use super::McpState;
use super::tools;
use crate::state::AppState;

/// Protocol versions understood by this server, newest first.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
/// Version echoed when the client requests an unsupported version.
pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// Guidance returned from `initialize`.
pub const INSTRUCTIONS: &str = "Nullpunkt only executes read-only SQL for MCP clients via run_readonly_query. INSERT, UPDATE, DELETE, DDL and other writes are rejected there. For any write or other statement, call propose_query so the user can review and run it manually in Nullpunkt; proposals are never executed by the backend. Only database connections the user explicitly enabled for MCP are visible; other connections return a generic not-found error. Use list_connections to discover available connection ids (profile UUIDs).";

/// Handle one newline-delimited JSON-RPC line. Returns the serialized response
/// line (without trailing newline), or `None` for notifications.
pub async fn handle_line(app: &AppState, mcp: &McpState, line: &str) -> Option<String> {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(_) => return Some(error_response(Value::Null, -32700, "Parse error")),
    };
    if value.is_array() {
        return Some(error_response(
            Value::Null,
            -32600,
            "Invalid Request: batches are not supported",
        ));
    }
    let Some(object) = value.as_object() else {
        return Some(error_response(Value::Null, -32600, "Invalid Request"));
    };

    // Messages without an id are notifications: no response, ever. In
    // particular a `tools/call` without an id must not execute anything.
    if !object.contains_key("id") {
        return None;
    }
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    if !(id.is_null() || id.is_string() || id.is_number()) {
        return Some(error_response(Value::Null, -32600, "Invalid Request"));
    }

    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error_response(
            id,
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\"",
        ));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Some(error_response(
            id,
            -32600,
            "Invalid Request: missing method",
        ));
    };

    let params = match object.get("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => return Some(error_response(id, -32602, "Invalid params")),
    };

    match method {
        "initialize" => Some(handle_initialize(id, &params)),
        "ping" => Some(success_response(id, json!({}))),
        "tools/list" => Some(success_response(
            id,
            json!({ "tools": tools::tool_definitions() }),
        )),
        "tools/call" => Some(handle_tools_call(app, mcp, id, &params).await),
        "notifications/initialized" | "notifications/cancelled" => {
            Some(success_response(id, json!({})))
        }
        _ => Some(error_response(id, -32601, "Method not found")),
    }
}

fn handle_initialize(id: Value, params: &Map<String, Value>) -> String {
    let requested = match params.get("protocolVersion") {
        None | Some(Value::Null) => None,
        Some(Value::String(version)) => Some(version.as_str()),
        Some(_) => return error_response(id, -32602, "Invalid params: protocolVersion"),
    };
    let protocol_version = requested
        .filter(|version| SUPPORTED_PROTOCOL_VERSIONS.contains(version))
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);
    let result = json!({
        "protocolVersion": protocol_version,
        "capabilities": {
            "tools": {
                "listChanged": false
            }
        },
        "serverInfo": {
            "name": "nullpunkt",
            "version": env!("CARGO_PKG_VERSION")
        },
        "instructions": INSTRUCTIONS
    });
    success_response(id, result)
}

async fn handle_tools_call(
    app: &AppState,
    mcp: &McpState,
    id: Value,
    params: &Map<String, Value>,
) -> String {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error_response(id, -32602, "Invalid params: missing tool name");
    };
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => {
            return error_response(id, -32602, "Invalid params: arguments must be an object");
        }
    };

    let started = Instant::now();
    let output = tools::call_tool(app, mcp, name, &arguments).await;
    let is_error = output.is_error;
    let message = if is_error {
        Some(output.text.clone())
    } else {
        None
    };
    mcp.record_activity(name, output.connection_name, output.sql, !is_error, message);
    tracing::debug!(
        tool = %name,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        error_kind = if is_error { "toolError" } else { "none" },
        "MCP tool call"
    );

    let result = json!({
        "content": [{
            "type": "text",
            "text": output.text
        }],
        "isError": output.is_error
    });
    success_response(id, result)
}

fn success_response(id: Value, result: Value) -> String {
    serialize(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    }))
}

fn error_response(id: Value, code: i64, message: &str) -> String {
    serialize(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    }))
}

fn serialize(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| {
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32603,"message":"Internal error"}}"#
            .to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::fixture;

    fn parse_response(line: Option<String>) -> Value {
        serde_json::from_str(&line.expect("expected a response")).unwrap()
    }

    #[tokio::test]
    async fn initialize_negotiates_protocol_version() {
        let fx = fixture();
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "test", "version": "1" } }
        })
        .to_string();
        let response = parse_response(handle_line(&fx.state, &fx.mcp, &request).await);
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(
            response["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
        assert_eq!(response["result"]["serverInfo"]["name"], "nullpunkt");
        assert_eq!(
            response["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        let instructions = response["result"]["instructions"].as_str().unwrap();
        assert!(instructions.contains("run_readonly_query"));
        assert!(instructions.contains("propose_query"));

        let request = json!({
            "jsonrpc": "2.0",
            "id": "abc",
            "method": "initialize",
            "params": { "protocolVersion": "2099-01-01" }
        })
        .to_string();
        let response = parse_response(handle_line(&fx.state, &fx.mcp, &request).await);
        assert_eq!(response["id"], "abc");
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
    }

    #[tokio::test]
    async fn tools_list_exposes_all_tool_names_and_schemas() {
        let fx = fixture();
        let request =
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }).to_string();
        let response = parse_response(handle_line(&fx.state, &fx.mcp, &request).await);
        let tools = response["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "list_connections",
                "list_schemas",
                "list_tables",
                "describe_table",
                "run_readonly_query",
                "list_editor_tabs",
                "get_editor_sql",
                "propose_query",
            ]
        );
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(tool["description"].as_str().is_some());
        }
    }

    #[tokio::test]
    async fn ping_and_unknown_method_and_invalid_params() {
        let fx = fixture();
        let ping = json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }).to_string();
        let response = parse_response(handle_line(&fx.state, &fx.mcp, &ping).await);
        assert_eq!(response["result"], json!({}));

        let unknown = json!({ "jsonrpc": "2.0", "id": 2, "method": "does/not/exist" }).to_string();
        let response = parse_response(handle_line(&fx.state, &fx.mcp, &unknown).await);
        assert_eq!(response["error"]["code"], -32601);
        assert_eq!(response["id"], 2);

        let invalid = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "arguments": {} }
        })
        .to_string();
        let response = parse_response(handle_line(&fx.state, &fx.mcp, &invalid).await);
        assert_eq!(response["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn notifications_get_no_response_and_parse_errors_use_id_null() {
        let fx = fixture();
        let notification =
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string();
        assert!(
            handle_line(&fx.state, &fx.mcp, &notification)
                .await
                .is_none()
        );

        let tool_notification = json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "params": { "name": "list_connections", "arguments": {} }
        })
        .to_string();
        assert!(
            handle_line(&fx.state, &fx.mcp, &tool_notification)
                .await
                .is_none()
        );
        assert!(fx.mcp.activity().is_empty());

        let parse_error = parse_response(handle_line(&fx.state, &fx.mcp, "{nope").await);
        assert_eq!(parse_error["id"], Value::Null);
        assert_eq!(parse_error["error"]["code"], -32700);

        let batch = parse_response(handle_line(&fx.state, &fx.mcp, "[{}]").await);
        assert_eq!(batch["id"], Value::Null);
        assert_eq!(batch["error"]["code"], -32600);
    }
}
