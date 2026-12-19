//! The MCP server (JSON-RPC 2.0) a provider's CLI on this PC calls during a turn. Transport
//! checks (loopback only, no browser, the turn's credential, body cap) are in `routes`; this
//! module answers `initialize`, `tools/list`, and `tools/call`. A `Read` tool's call answers
//! rows; a card tool's call only drafts a card (G7-03) and answers its id.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::Assistant;
use crate::tools::{CallError, Grant, ToolKind, ToolRows};
use crate::{cards, now_ms, survey};

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// The reply to one JSON-RPC message, or `None` for a notification.
pub(crate) async fn handle(
    assistant: &Assistant,
    grant: &Arc<Grant>,
    body: &[u8],
) -> Option<Value> {
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return Some(error(&Value::Null, -32700, "parse error"));
    };
    let (Some(method), true) = (body["method"].as_str(), body["jsonrpc"] == "2.0") else {
        return Some(error(&Value::Null, -32600, "invalid request"));
    };
    let id = body.get("id")?.clone();
    let empty = Value::Object(Map::new());
    let params = body.get("params").unwrap_or(&empty);
    let Some(params) = params.as_object() else {
        return Some(error(&id, -32602, "invalid params"));
    };
    let reply = match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str);
            let version = asked
                .filter(|asked| PROTOCOL_VERSIONS.contains(asked))
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "Simi GCS", "version": env!("CARGO_PKG_VERSION") },
                "instructions": crate::INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": list(assistant, grant) }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str);
            let arguments = match params.get("arguments") {
                None => Some(Map::new()),
                Some(Value::Object(arguments)) => Some(arguments.clone()),
                Some(_) => None,
            };
            let (Some(name), Some(arguments)) = (name, arguments) else {
                return Some(error(&id, -32602, "invalid params"));
            };
            match call(assistant, grant, name, &arguments).await {
                Ok(answer) => content(&answer, false),
                Err(failure) => content(&json!({ "error": failure.code() }), true),
            }
        }
        _ => return Some(error(&id, -32601, "method not found")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": reply }))
}

/// The `Read` and card tools the caller's role reaches.
fn list(assistant: &Assistant, grant: &Grant) -> Vec<Value> {
    let Some(toolbox) = assistant.inner.toolbox.get() else {
        return Vec::new();
    };
    let mut tools: Vec<Value> = toolbox
        .registry
        .iter()
        .filter(|tool| tool.reached_by(grant.role))
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            })
        })
        .collect();
    if grant.survey.is_some() {
        tools.extend(survey::tools());
    }
    tools
}

async fn call(
    assistant: &Assistant,
    grant: &Grant,
    name: &str,
    arguments: &Map<String, Value>,
) -> Result<Value, CallError> {
    if let Some(answer) = survey::call(assistant, grant, name, arguments).await {
        return answer;
    }
    let toolbox = assistant
        .inner
        .toolbox
        .get()
        .ok_or(CallError::UnknownTool)?;
    let tool = toolbox.registry.get(name).ok_or(CallError::UnknownTool)?;
    if tool.kind == ToolKind::Proposal {
        if !tool.reached_by(grant.role) {
            return Err(CallError::UnknownTool);
        }
        if grant.session_ended() {
            return Err(CallError::Refused {
                status: 401,
                code: "unauthorized".to_owned(),
            });
        }
        let now = now_ms((assistant.inner.clock)());
        let (card, request) = cards::propose(grant, tool, arguments, now)?;
        return Ok(json!({ "card": card, "request": request }));
    }
    let call = grant.start_call()?;
    let body = match toolbox.read(tool, arguments, grant.session()).await {
        Err(CallError::Refused { status: 401, code }) => {
            grant.end_session();
            return Err(CallError::Refused { status: 401, code });
        }
        body => body?,
    };
    let read_at_ms = now_ms((assistant.inner.clock)());
    let rows = ToolRows::of(&tool.name, call, arguments.clone(), read_at_ms, body);
    grant.keep(rows.clone());
    Ok(json!({ "rows": rows.rows }))
}

fn content(payload: &Value, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": payload.to_string() }],
        "isError": is_error,
    })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}
