//! MCP over HTTP: one JSON-RPC message per POST, answered with JSON.

use serde_json::{Value, json};

use crate::auth::Device;

use super::http::{Request, Response};

/// A tool call of a signed-in client, for the daemon.
#[derive(Debug, Clone)]
pub struct Call {
    /// The client's id in the connector store.
    pub client: String,
    pub label: String,
    pub name: String,
    pub arguments: Value,
}

/// Runs a call on the daemon.
pub type Tool<'a> = &'a dyn Fn(Call) -> Result<Value, String>;

const VERSIONS: [&str; 3] = ["2025-11-25", "2025-06-18", "2025-03-26"];

const INSTRUCTIONS: &str = "\
perch runs coding and writing agents on the user's own machine. Use these tools \
to hand it a task and to check on it. Call list_targets first, then hand_task \
with a complete, self-contained description: the agent there does not see this \
conversation. A task starts only after the user approves it in perch; tell them \
so. Use task_status to follow it.";

fn tools() -> Value {
    json!([
        {
            "name": "list_targets",
            "description": "The places a task can be handed to. Each is set up by the user in perch (a watcher for remote tasks) and fixes the folder and agent.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "hand_task",
            "description": "Hand a task to perch. It waits until the user approves it in perch, then an agent works on it. Returns the task id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "A target name from list_targets. May be left out when there is only one." },
                    "title": { "type": "string", "description": "A short label for the user's inbox." },
                    "task": { "type": "string", "description": "Complete instructions, at most 8000 bytes." }
                },
                "required": ["task"]
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false }
        },
        {
            "name": "task_status",
            "description": "The state of a task you handed over: waiting for approval, queued, running, done, failed or rejected, with the agent's final reply once there is one.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "integer" } },
                "required": ["id"]
            },
            "annotations": { "readOnlyHint": true }
        },
        {
            "name": "list_tasks",
            "description": "The tasks you handed over, newest first.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true }
        }
    ])
}

fn rpc_error(id: Value, code: i32, message: &str) -> Response {
    Response::json(
        200,
        &json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }),
    )
}

pub fn serve(request: &Request, client: &Device, tool: Tool<'_>) -> Response {
    if request.media_type() != "application/json" {
        return Response::error(400, "send application/json");
    }
    let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
        return rpc_error(Value::Null, -32700, "not JSON");
    };
    if !message.is_object() {
        return rpc_error(Value::Null, -32600, "send one message per request");
    }
    let method = message["method"].as_str().unwrap_or("");
    // Notifications and responses get no answer.
    let Some(id) = message.get("id").filter(|_| !method.is_empty()).cloned() else {
        return Response::json(202, &Value::Null).empty();
    };
    let params = &message["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = VERSIONS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&VERSIONS[1]);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "perch", "version": env!("CARGO_PKG_VERSION") },
                "instructions": INSTRUCTIONS,
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("").to_string();
            if !tools()
                .as_array()
                .is_some_and(|all| all.iter().any(|t| t["name"] == name.as_str()))
            {
                return rpc_error(id, -32602, "unknown tool");
            }
            let call = Call {
                client: client.id.clone(),
                label: client.label.clone(),
                name,
                arguments: params["arguments"].clone(),
            };
            match tool(call) {
                Ok(value) => json!({
                    "content": [{ "type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default() }],
                }),
                Err(error) => json!({
                    "content": [{ "type": "text", "text": format!("error: {error}") }],
                    "isError": true,
                }),
            }
        }
        _ => return rpc_error(id, -32601, "unknown method"),
    };
    Response::json(
        200,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
}
