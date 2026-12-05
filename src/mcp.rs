//! `perch mcp`: an MCP server (JSON-RPC over stdio) that gives an agent tools
//! to run a swarm of sub-agents in visible perch panes. perch passes it to
//! Claude panes with `--mcp-config`; any MCP client inside perch can use it.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::cli;
use crate::ipc::{self, Request, SpawnReq};

const INSTRUCTIONS: &str = "\
You run inside perch, a terminal multiplexer the user is watching. These tools \
start sub-agents in their own panes next to yours: the user sees them work live \
and can step in. Use them for independent subtasks that can run in parallel \
(e.g. one agent per module, per failing test file, per research question).

- spawn_agent: one clear, self-contained task per agent. They do not see this \
conversation, so include the context, files and the expected output. Give each a \
short name.
- wait_for_agents: blocks until they finish and returns each agent's final reply. \
Call it again if it times out.
- An agent in state needs_input is waiting on a permission prompt or a question: \
read_agent shows its screen, send_to_agent answers it, or ask the user to look at \
that pane.
- send_to_agent also gives a finished agent a follow-up task.
- close_agent when you no longer need a pane. Don't spawn agents for small work \
you can do yourself.";

fn tools() -> Value {
    json!([
        {
            "name": "spawn_agent",
            "description": "Start a sub-agent (default: Claude Code) in a new visible perch pane with a task. Returns its pane id right away; the agent works in parallel. Use wait_for_agents to collect results.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "task": { "type": "string", "description": "Complete instructions for the agent, sent as its first prompt. Self-contained: it does not see your conversation." },
                    "name": { "type": "string", "description": "Short label shown on its pane and in the sidebar, e.g. 'tests' or 'api-docs'." },
                    "preset": { "type": "string", "description": "perch preset to run (default from config, usually 'claude'). Other presets e.g. 'codex' if configured." },
                    "command": { "type": "string", "description": "Instead of an agent: a shell command to run in the pane (dev server, test watcher). Leave task empty then." },
                    "cwd": { "type": "string", "description": "Working directory. Default: yours." },
                    "placement": { "type": "string", "enum": ["split", "workspace"], "description": "split (default): tile next to you. workspace: its own sidebar tab." }
                }
            }
        },
        {
            "name": "list_agents",
            "description": "List the agents you spawned with their state (starting, working, done, needs_input, exited) and last message. all=true lists every perch pane.",
            "inputSchema": { "type": "object", "properties": { "all": { "type": "boolean" } } }
        },
        {
            "name": "wait_for_agents",
            "description": "Wait until agents are done, need input or exited, then return each one's state and final reply. Default: all agents you spawned.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "panes": { "type": "array", "items": { "type": "integer" }, "description": "Pane ids. Default: all your agents." },
                    "until": { "type": "string", "enum": ["all", "any"], "description": "all (default) or return as soon as any one settles." },
                    "timeout_secs": { "type": "integer", "description": "Give up after this long and return current states (default 300, max 1800)." }
                }
            }
        },
        {
            "name": "read_agent",
            "description": "An agent's final reply of its last turn and the current text on its screen (e.g. to see what permission it is asking for).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane": { "type": "integer" },
                    "lines": { "type": "integer", "description": "Screen lines from the bottom (default 40)." }
                },
                "required": ["pane"]
            }
        },
        {
            "name": "send_to_agent",
            "description": "Type text into an agent's pane and press Enter: a follow-up task, an answer to its question, or a key like '1' / 'y' for a permission prompt.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "pane": { "type": "integer" },
                    "text": { "type": "string" },
                    "enter": { "type": "boolean", "description": "Press Enter after the text (default true)." }
                },
                "required": ["pane", "text"]
            }
        },
        {
            "name": "history_export",
            "description": "Read one page of versioned agent history on the local daemon. Only available outside perch panes. Pass back its cursor to continue.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cursor": { "type": "string" },
                    "since_ms": { "type": "integer", "minimum": 0, "description": "First page only, inclusive Unix milliseconds" },
                    "agent": { "type": "string", "description": "Optional thread ID; keep it fixed when resuming" }
                }
            }
        },
        {
            "name": "close_agent",
            "description": "Stop an agent and close its pane.",
            "inputSchema": { "type": "object", "properties": { "pane": { "type": "integer" } }, "required": ["pane"] }
        }
    ])
}

fn arg_str(a: &Value, k: &str) -> Option<String> {
    a.get(k)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

fn arg_pane(a: &Value) -> Result<u32> {
    a.get("pane")
        .and_then(Value::as_u64)
        .map(|p| p as u32)
        .context("pane (integer) is required")
}

fn call(name: &str, a: &Value) -> Result<Value> {
    let from = ipc::own_pane();
    let token = ipc::own_token();
    Ok(match name {
        "spawn_agent" => {
            let req = SpawnReq {
                from,
                token,
                name: arg_str(a, "name"),
                task: arg_str(a, "task"),
                preset: arg_str(a, "preset"),
                command: arg_str(a, "command"),
                cwd: arg_str(a, "cwd")
                    .map(|dir| crate::cli::absolute_str(&dir))
                    .transpose()?,
                placement: arg_str(a, "placement"),
                focus: false,
            };
            anyhow::ensure!(
                req.task.is_some() || req.command.is_some(),
                "give a task (or a command)"
            );
            let v = ipc::request(&Request::Spawn(req))?;
            json!({ "spawned": v["pane"], "next": "call wait_for_agents to collect the result" })
        }
        "list_agents" => {
            let panes = cli::list()?;
            if a.get("all").and_then(Value::as_bool) == Some(true) || from.is_none() {
                json!(panes)
            } else {
                let mine = cli::my_agents(&panes);
                json!(
                    panes
                        .into_iter()
                        .filter(|p| p["id"].as_u64().is_some_and(|i| mine.contains(&(i as u32))))
                        .collect::<Vec<_>>()
                )
            }
        }
        "wait_for_agents" => {
            let ids = a.get("panes").and_then(Value::as_array).map(|v| {
                v.iter()
                    .filter_map(Value::as_u64)
                    .map(|i| i as u32)
                    .collect()
            });
            let any = a.get("until").and_then(Value::as_str) == Some("any");
            let secs = a
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(300)
                .clamp(1, 1800);
            let (finished, agents) = cli::wait(ids, any, Duration::from_secs(secs))?;
            json!({ "finished": finished, "agents": agents })
        }
        "read_agent" => {
            let v = ipc::request(&Request::Read {
                from,
                token: token.clone(),
                pane: arg_pane(a)?,
                lines: a.get("lines").and_then(Value::as_u64).map(|n| n as usize),
            })?;
            json!({ "agent": v["pane"], "reply": v["reply"], "screen": v["screen"] })
        }
        "send_to_agent" => {
            let text = a
                .get("text")
                .and_then(Value::as_str)
                .context("text is required")?
                .to_string();
            let enter = a.get("enter").and_then(Value::as_bool).unwrap_or(true);
            ipc::request(&Request::Send {
                from,
                token: token.clone(),
                pane: arg_pane(a)?,
                text,
                enter,
                in_pane: false,
            })?;
            json!({ "sent": true })
        }
        "history_export" => {
            let req =
                serde_json::from_value(a.clone()).context("invalid history export arguments")?;
            ipc::request(&Request::HistoryExport(req))?
        }
        "close_agent" => {
            ipc::request(&Request::Close {
                from,
                token: token.clone(),
                pane: arg_pane(a)?,
            })?;
            json!({ "closed": true })
        }
        other => anyhow::bail!("unknown tool {other}"),
    })
}

fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => json!({
            "protocolVersion": params.get("protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "perch", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call(name, &args) {
                Ok(v) => {
                    json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default() }] })
                }
                Err(e) => {
                    json!({ "content": [{ "type": "text", "text": format!("error: {e:#}") }], "isError": true })
                }
            }
        }
        _ => {
            return Some(
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("unknown method {method}") } }),
            );
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

pub fn serve() -> Result<()> {
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let mut calls = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Each request on its own thread: wait_for_agents blocks for minutes.
        let out = out.clone();
        calls.retain(|c: &std::thread::JoinHandle<()>| !c.is_finished());
        calls.push(std::thread::spawn(move || {
            if let Some(reply) = handle(&msg) {
                let mut o = out.lock().unwrap();
                let _ = writeln!(o, "{reply}");
                let _ = o.flush();
            }
        }));
    }
    // Answer what was asked before stdin closed, but don't outlive the
    // client for long (a wait can run for 30 minutes).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while calls.iter().any(|c| !c.is_finished()) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_and_list_tools() {
        let init = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}})).unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "perch");
        let list = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "spawn_agent",
                "list_agents",
                "wait_for_agents",
                "read_agent",
                "send_to_agent",
                "history_export",
                "close_agent"
            ]
        );
        // Notifications get no reply.
        assert!(
            handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none()
        );
    }

    #[test]
    fn tool_errors_are_results() {
        let r = handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "spawn_agent", "arguments": {}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
    }
}
