//! Prompts waiting for an agent's turn to end (#80). The daemon owns the
//! queue, so it survives a client reload and, saved in the store, a daemon
//! restart. One prompt goes out per finished turn, next first; `send` takes
//! one out of line, into the running turn where the provider can take it.

use serde_json::json;

use crate::layout::PaneId;
use crate::proto::{QueueAction, QueuedPrompt};

use super::agent::{self, AgentPane};
use super::state::Server;

/// Most prompts one agent holds.
pub const MAX_QUEUE: usize = 20;

impl Server {
    /// `agent_queue` from a client outside panes.
    pub(super) fn agent_queue(
        &mut self,
        pane: PaneId,
        action: QueueAction,
        item: Option<u64>,
        text: Option<String>,
        to: Option<usize>,
    ) -> Result<(), String> {
        let agent = self.active_agent_mut(pane)?;
        let index = |agent: &AgentPane| -> Result<usize, String> {
            let id = item.ok_or("which queued prompt?")?;
            agent
                .queue
                .iter()
                .position(|q| q.id == id)
                .ok_or_else(|| "that prompt is no longer queued".to_string())
        };
        if matches!(action, QueueAction::Add | QueueAction::Send) {
            agent.queue_held = false;
        }
        match action {
            QueueAction::Add => {
                let text = checked(text)?;
                if agent.queue.len() >= MAX_QUEUE {
                    return Err(format!("the queue holds {MAX_QUEUE} prompts"));
                }
                let id = agent.next_queued;
                agent.next_queued += 1;
                agent.queue.push(QueuedPrompt { id, text });
            }
            QueueAction::Edit => {
                let text = checked(text)?;
                let i = index(agent)?;
                agent.queue[i].text = text;
            }
            QueueAction::Remove => {
                let i = index(agent)?;
                agent.queue.remove(i);
            }
            QueueAction::Move => {
                let i = index(agent)?;
                let to = to.ok_or("move where?")?.min(agent.queue.len() - 1);
                let item = agent.queue.remove(i);
                agent.queue.insert(to, item);
            }
            QueueAction::Send => {
                let i = index(agent)?;
                if agent.busy {
                    let text = agent.queue[i].text.clone();
                    let event = agent.steer(&text)?;
                    agent.queue.remove(i);
                    self.queue_saved(pane);
                    self.agent_emit(pane, vec![event]);
                    self.publish_state();
                    return Ok(());
                }
                // Idle: it goes first and out at once.
                let item = agent.queue.remove(i);
                agent.queue.insert(0, item);
            }
        }
        self.queue_saved(pane);
        self.publish_state();
        self.queue_next(pane);
        Ok(())
    }

    /// Send the next queued prompt if the agent waits for one: idle, with
    /// no open request, no usage limit and no handoff brief being written.
    pub(super) fn queue_next(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        if agent.queue.is_empty()
            || agent.queue_held
            || agent.busy
            || !agent.pending.is_empty()
            || agent.limit.is_some()
            || agent.brief.is_some()
            || agent.links.archived
        {
            return;
        }
        let item = agent.queue.remove(0);
        if agent.queue.is_empty() {
            agent.queue_held = false;
        }
        if let Err(error) = self.client_prompt(pane, &item.text, true) {
            // It stays next; the user sees why it didn't go.
            if let Ok(agent) = self.agent_mut(pane) {
                agent.queue.insert(0, item);
            }
            self.agent_emit(
                pane,
                vec![json!({
                    "kind": "notice", "level": "warn",
                    "text": format!("the queued prompt was not sent: {error}"),
                })],
            );
            self.publish_state();
            return;
        }
        self.queue_saved(pane);
        self.publish_state();
    }

    /// Write the queue to the store.
    pub(super) fn queue_saved(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        let id = agent.id.clone();
        let json = (!agent.queue.is_empty())
            .then(|| serde_json::to_string(&agent.queue).ok())
            .flatten();
        if let Some(store) = self.store.as_mut() {
            store.set_queue(&id, json.as_deref());
        }
    }
}

/// A restored queue: well-formed items only, ids that stay unique.
pub(super) fn restore(agent: &mut AgentPane, json: Option<&str>) {
    let mut queue: Vec<QueuedPrompt> = json
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    queue.retain(|q| !q.text.trim().is_empty() && q.text.len() <= agent::MAX_PROMPT);
    queue.truncate(MAX_QUEUE);
    agent.next_queued = queue.iter().map(|q| q.id).max().unwrap_or(0) + 1;
    agent.queue = queue;
}

fn checked(text: Option<String>) -> Result<String, String> {
    let text = text.unwrap_or_default();
    let text = text.trim_end();
    if text.trim().is_empty() {
        return Err("empty prompt".into());
    }
    if text.len() > agent::MAX_PROMPT {
        return Err(format!("prompt longer than {} bytes", agent::MAX_PROMPT));
    }
    Ok(text.to_owned())
}
