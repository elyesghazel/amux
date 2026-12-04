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
/// Most bytes of queued text per agent: the queue goes out with every state.
pub const MAX_QUEUE_BYTES: usize = 128 << 10;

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
        let bytes = |agent: &AgentPane, without: Option<usize>| -> usize {
            agent
                .queue
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != without)
                .map(|(_, q)| q.text.len())
                .sum()
        };
        match action {
            QueueAction::Add => {
                let text = checked(text)?;
                if agent.queue.len() >= MAX_QUEUE {
                    return Err(format!("the queue holds {MAX_QUEUE} prompts"));
                }
                if bytes(agent, None) + text.len() > MAX_QUEUE_BYTES {
                    return Err(format!(
                        "the queue holds {} KiB of text",
                        MAX_QUEUE_BYTES >> 10
                    ));
                }
                let id = agent.next_queued;
                agent.next_queued += 1;
                agent.queue.push(QueuedPrompt { id, text });
            }
            QueueAction::Edit => {
                let text = checked(text)?;
                let i = index(agent)?;
                if bytes(agent, Some(i)) + text.len() > MAX_QUEUE_BYTES {
                    return Err(format!(
                        "the queue holds {} KiB of text",
                        MAX_QUEUE_BYTES >> 10
                    ));
                }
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
                    // Not into a handoff brief: it would end up in the next thread.
                    if agent.brief_writing() {
                        return Err(
                            "the agent is writing its handoff brief: wait for it, or stop it first"
                                .into(),
                        );
                    }
                    let item = agent.queue[i].clone();
                    let event = agent.steer(&item)?;
                    agent.queue.remove(i);
                    agent.queue_held = false;
                    self.room_stop(pane);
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
        if matches!(action, QueueAction::Add | QueueAction::Send) {
            agent.queue_held = false;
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

    /// Hold the queue until the user adds or sends a prompt.
    pub(super) fn queue_hold(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        if !agent.queue.is_empty() && !agent.queue_held {
            agent.queue_held = true;
            self.publish_state();
        }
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

/// A restored queue: well-formed items only, ids that stay unique. New ids
/// start at the clock, so one removed before the restart is not handed out
/// again (a stale client could otherwise edit the wrong prompt).
pub(super) fn restore(agent: &mut AgentPane, json: Option<&str>, now_ms: u64) {
    let items: Vec<serde_json::Value> = json
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    let mut queue: Vec<QueuedPrompt> = Vec::new();
    let mut bytes = 0;
    for item in items {
        let Ok(q) = serde_json::from_value::<QueuedPrompt>(item) else {
            continue;
        };
        if q.text.trim().is_empty()
            || q.text.len() > agent::MAX_PROMPT
            || queue.iter().any(|p| p.id == q.id)
            || queue.len() >= MAX_QUEUE
            || bytes + q.text.len() > MAX_QUEUE_BYTES
        {
            continue;
        }
        bytes += q.text.len();
        queue.push(q);
    }
    let max = queue.iter().map(|q| q.id).max().unwrap_or(0);
    agent.next_queued = (max + 1).max(now_ms);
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
