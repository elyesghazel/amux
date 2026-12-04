//! Tool calls of a remote MCP client (#39). A client hands text to a watcher
//! of the source "remote tasks" and sees only what it handed over itself.

use serde_json::{Value, json};

use crate::proto::WatcherSource;

use super::super::connector::Call;
use super::super::state::Server;
use super::random_hex;
use super::source::Event;

/// The most a task may say.
pub const MAX_TASK: usize = 8000;
const MAX_TITLE: usize = 120;

/// The key prefix of the items a client handed over.
fn prefix(client: &str) -> String {
    format!("mcp:{client}:")
}

impl Server {
    /// Run a tool call of a signed-in client.
    pub(in crate::server) fn connector_call(&mut self, call: Call) -> Result<Value, String> {
        match call.name.as_str() {
            "list_targets" => Ok(json!({ "targets": self.mcp_targets() })),
            "hand_task" => self.mcp_hand(&call),
            "task_status" => {
                let id = call.arguments["id"].as_u64().ok_or("give the task id")?;
                self.mcp_tasks(&call.client)
                    .into_iter()
                    .find(|t| t["id"] == id)
                    .ok_or_else(|| format!("no task {id} of yours"))
            }
            "list_tasks" => {
                let mut tasks = self.mcp_tasks(&call.client);
                tasks.reverse();
                tasks.truncate(50);
                Ok(json!({ "tasks": tasks }))
            }
            _ => Err("unknown tool".into()),
        }
    }

    /// Enabled watchers of the source "remote tasks": id and name.
    fn mcp_targets(&self) -> Vec<String> {
        self.watchers
            .list
            .iter()
            .filter(|w| w.spec.enabled && w.spec.source == WatcherSource::Mcp)
            .map(|w| w.spec.name.clone())
            .collect()
    }

    fn mcp_hand(&mut self, call: &Call) -> Result<Value, String> {
        let task = call.arguments["task"].as_str().unwrap_or("").trim();
        if task.is_empty() {
            return Err("the task is empty".into());
        }
        if task.len() > MAX_TASK {
            return Err(format!("the task is longer than {MAX_TASK} bytes"));
        }
        let targets: Vec<(u64, String)> = self
            .watchers
            .list
            .iter()
            .filter(|w| w.spec.enabled && w.spec.source == WatcherSource::Mcp)
            .map(|w| (w.id(), w.spec.name.clone()))
            .collect();
        let id = match call.arguments["target"].as_str().map(str::trim) {
            Some(name) if !name.is_empty() => targets
                .iter()
                .find(|(_, n)| n == name)
                .map(|(id, _)| *id)
                .ok_or_else(|| format!("no target '{name}'; see list_targets"))?,
            _ => match targets.as_slice() {
                [(id, _)] => *id,
                [] => return Err("the user has set up no target for remote tasks in perch".into()),
                _ => return Err("name a target; see list_targets".into()),
            },
        };
        let title = call.arguments["title"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| task.lines().next().unwrap_or(task));
        let title: String = title.chars().take(MAX_TITLE).collect();
        let key = format!("{}{}", prefix(&call.client), random_hex(16)?);
        let event = Event {
            keys: vec![key.clone()],
            title,
            body: task.to_string(),
            authors: vec![call.label.clone()],
            ..Event::default()
        };
        if !self.take_event(id, event) {
            return Err("too many tasks wait already; try again later".into());
        }
        self.items_start();
        let item = self
            .watchers
            .items
            .iter()
            .find(|i| i.keys.contains(&key))
            .ok_or("the task was filtered out by the target's filter")?;
        Ok(json!({
            "id": item.meta.id,
            "status": item.meta.status,
            "note": "The task waits until the user approves it in perch.",
        }))
    }

    /// The tasks `client` handed over, oldest first.
    fn mcp_tasks(&self, client: &str) -> Vec<Value> {
        let prefix = prefix(client);
        self.watchers
            .items
            .iter()
            .filter(|i| i.keys.iter().any(|k| k.starts_with(&prefix)))
            .map(|i| {
                let m = &i.meta;
                json!({
                    "id": m.id,
                    "status": m.status,
                    "title": m.title,
                    "reason": m.reason,
                    "created_ms": m.created_ms,
                    "started_ms": m.started_ms,
                    "ended_ms": m.ended_ms,
                    "summary": m.summary,
                    "branch": m.branch,
                })
            })
            .collect()
    }
}
