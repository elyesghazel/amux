//! Continuing an agent's work in a new thread with a brief (#57).
//!
//! From a context threshold (`[agents] handoff_at`) the pane offers it. A
//! full-scope client outside every pane asks with `agent_brief`: once the
//! agent is idle (a running turn is never interrupted), perch sends one fixed
//! prompt for a brief and denies every tool request until that turn ends. The
//! brief is the agent's text, so it is untrusted: clients put it into the
//! new-task box as text and never send it on their own. `new_agent` with
//! `continue_from` then starts the new thread from whatever the person sent
//! (folder, model and mode checked like any new agent's, nothing carried by
//! the daemon), links both threads and settles the old one.

use serde_json::json;

use crate::layout::{PaneId, Split};
use crate::proto::{AgentLink, AgentState};

use super::agent::{self, Brief, BriefPhase, brief::BRIEF_PROMPT};
use super::agent_panes::now_ms;
use super::state::Server;

impl Server {
    /// Ask agent pane `pane` for a handoff brief. The caller made sure the
    /// client is full scope and outside every pane.
    pub fn agent_brief(&mut self, pane: PaneId) -> Result<(), String> {
        let agent = self.agent_mut(pane)?;
        if agent.limit.is_some() {
            return Err(
                "the agent stopped at a usage limit: continue it on another provider or resume it first"
                    .into(),
            );
        }
        if agent.brief_waiting() || agent.brief_writing() {
            return Ok(());
        }
        agent.brief = Some(Brief {
            phase: BriefPhase::Waiting,
            since_ms: now_ms(),
        });
        if agent.busy || !agent.pending.is_empty() {
            self.agent_emit(pane, vec![json!({"kind": "brief", "state": "waiting"})]);
            self.publish_state();
            return Ok(());
        }
        self.send_brief(pane).inspect_err(|_| {
            if let Ok(agent) = self.agent_mut(pane) {
                agent.brief = None;
            }
        })
    }

    /// Send the brief prompt to the idle agent: the brief turn starts. It is
    /// recorded as a `brief` event, not as a `user` one.
    fn send_brief(&mut self, pane: PaneId) -> Result<(), String> {
        self.ensure_running(pane)?;
        let agent = self.agent_mut(pane)?;
        agent.prompt(BRIEF_PROMPT)?;
        if let Some(brief) = agent.brief.as_mut() {
            brief.phase = BriefPhase::Writing {
                text: String::new(),
                stopped: false,
            };
        }
        let p = self.panes.get_mut(&pane).unwrap();
        p.ring = None;
        p.state = AgentState::Working;
        p.working = true;
        self.agent_emit(pane, vec![json!({"kind": "brief", "state": "writing"})]);
        self.publish_state();
        Ok(())
    }

    /// A waiting brief goes out once its agent is idle. One whose turn ended
    /// at a usage limit, or whose process is gone, is dropped instead.
    pub(super) fn brief_when_idle(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        if !agent.brief_waiting() || agent.busy || !agent.pending.is_empty() {
            return;
        }
        let reason = if agent.limit.is_some() {
            Some("the agent stopped at a usage limit")
        } else if !agent.running() {
            Some("the agent stopped")
        } else {
            None
        };
        let result = match reason {
            Some(reason) => Err(reason.to_string()),
            None => self.send_brief(pane),
        };
        if let Err(reason) = result {
            self.brief_failed(pane, &reason);
        }
    }

    /// Drop the brief asked for but not written yet, with a `brief` event
    /// saying why. A ready brief stays.
    pub(super) fn brief_failed(&mut self, pane: PaneId, reason: &str) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        if !agent.brief_waiting() && !agent.brief_writing() {
            return;
        }
        agent.brief = None;
        self.agent_emit(
            pane,
            vec![json!({"kind": "brief", "state": "failed", "reason": reason})],
        );
        self.publish_state();
    }

    /// A prompt from anyone: while the brief is written it waits (refused), a
    /// waiting brief is dropped (the person moved on, and the prompt would
    /// run first), and a ready one is dropped too. A settled thread that gets
    /// a prompt is active again; its link stays.
    pub(super) fn brief_before_prompt(&mut self, pane: PaneId) -> Result<(), String> {
        let agent = self.agent_mut(pane)?;
        if agent.brief_writing() {
            return Err(
                "the agent is writing its handoff brief: wait for it, or stop it first".into(),
            );
        }
        let cancelled = agent.brief_waiting();
        agent.brief = None;
        let unsettled = std::mem::take(&mut agent.links.settled);
        if unsettled {
            self.save_links(pane);
        }
        if cancelled {
            self.agent_emit(
                pane,
                vec![json!({"kind": "brief", "state": "cancelled", "reason": "a new prompt was sent"})],
            );
        }
        Ok(())
    }

    /// Stop pressed during the brief turn: no brief from it.
    pub(super) fn brief_stopped(&mut self, pane: PaneId) {
        if let Ok(agent) = self.agent_mut(pane)
            && let Some(Brief {
                phase: BriefPhase::Writing { stopped, .. },
                ..
            }) = agent.brief.as_mut()
        {
            *stopped = true;
        }
    }

    /// Check that agent pane `from` has a brief to continue from, before the
    /// new thread starts.
    pub(super) fn continue_source(&mut self, from: PaneId) -> Result<(), String> {
        let agent = self.agent_mut(from)?;
        if agent.brief_ready().is_none() {
            return Err(format!(
                "pane {from} has no handoff brief to continue from: ask for one first"
            ));
        }
        Ok(())
    }

    /// Where the new thread goes: next to the old one when the old one's
    /// workspace is still there and the new thread runs in the same folder,
    /// so a worktree workspace keeps its worktree; else a workspace of its
    /// own (None).
    pub(super) fn continue_place(
        &self,
        from: PaneId,
        cwd: Option<&std::path::Path>,
    ) -> Option<usize> {
        let old = self.panes.get(&from)?.agent.as_deref()?.spec.workdir()?;
        let same =
            |p: &std::path::Path| std::fs::canonicalize(p).ok() == std::fs::canonicalize(&old).ok();
        if !cwd.is_some_and(same) {
            return None;
        }
        self.ws_of(from)
    }

    /// Put the new thread `to` next to `from` in workspace `wi`.
    pub(super) fn continue_split(&mut self, wi: usize, from: PaneId, to: PaneId) {
        self.workspaces[wi].root.split(from, to, Split::Horizontal);
    }

    /// Link the old thread `from` and the new one `to`, settle the old one,
    /// and mark both chats.
    pub(super) fn continue_link(&mut self, from: PaneId, to: PaneId) {
        let link = |s: &Server, pane: PaneId| {
            let p = s.panes.get(&pane)?;
            let agent = p.agent.as_deref()?;
            Some(AgentLink {
                agent: agent.id.clone(),
                provider: agent.spec.provider.clone(),
                title: agent::clip(&p.title(), 200),
            })
        };
        let (Some(old), Some(new)) = (link(self, from), link(self, to)) else {
            return;
        };
        if let Ok(agent) = self.agent_mut(from) {
            agent.brief = None;
            agent.links.continued_to = Some(new.clone());
            agent.links.settled = true;
        }
        if let Some(p) = self.panes.get_mut(&from) {
            p.ring = None;
        }
        if let Ok(agent) = self.agent_mut(to) {
            agent.links.continued_from = Some(old.clone());
        }
        self.save_links(from);
        self.save_links(to);
        self.agent_emit(
            from,
            vec![json!({"kind": "continued_to", "agent": new.agent, "provider": new.provider, "title": new.title})],
        );
        self.agent_emit(
            to,
            vec![json!({"kind": "continued_from", "agent": old.agent, "provider": old.provider, "title": old.title})],
        );
        self.publish_state();
    }

    pub(super) fn save_links(&mut self, pane: PaneId) {
        let Some(agent) = self.panes.get(&pane).and_then(|p| p.agent.as_deref()) else {
            return;
        };
        let (id, json) = (agent.id.clone(), serde_json::to_string(&agent.links));
        if let (Some(store), Ok(json)) = (self.store.as_mut(), json) {
            store.set_links(&id, &json);
        }
    }

    /// Apply `[agents] handoff_at` to every agent pane.
    pub(super) fn apply_continue_at(&mut self) {
        let at = self.cfg.agents.continue_at();
        for p in self.panes.values_mut() {
            if let Some(agent) = p.agent.as_deref_mut() {
                agent.continue_at = at;
            }
        }
    }
}
