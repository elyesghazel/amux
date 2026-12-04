//! Settling keeps a thread in its workspace. Archiving stops its idle
//! process and takes it out of the layout, with its history and provider
//! session still attached to the same agent.

use std::path::Path;

use ratatui::layout::Rect;

use crate::layout::{Node, PaneId};
use crate::proto::{AgentState, ThreadAction, WorkspaceId};

use super::agent::AgentPane;
use super::state::{Server, Workspace};

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

impl Server {
    pub(super) fn active_agent_mut(&mut self, pane: PaneId) -> Result<&mut AgentPane, String> {
        let agent = self.agent_mut(pane)?;
        if agent.links.archived {
            return Err("restore the archived thread first".into());
        }
        Ok(agent)
    }

    pub(super) fn archived(&self, pane: PaneId) -> bool {
        self.panes
            .get(&pane)
            .and_then(|p| p.agent.as_deref())
            .is_some_and(|a| a.links.archived)
    }

    /// An archived thread was closed: drop what only it still held on to.
    /// Returns its workspace if no other archived thread came from it.
    pub(super) fn forget_archived(&mut self, pane: PaneId) -> Option<Workspace> {
        self.unwatch(pane);
        let wanted: Vec<_> = self
            .panes
            .values()
            .filter_map(|p| p.agent.as_deref()?.archived_from)
            .collect();
        let orphan = self
            .archived_workspaces
            .keys()
            .copied()
            .find(|id| !wanted.contains(id))?;
        self.archived_workspaces.remove(&orphan)
    }

    /// Archived threads that came from workspace `ws` or work below `dir`:
    /// removing that worktree would leave them without a folder.
    pub(super) fn archived_in(&self, ws: WorkspaceId, dir: &Path) -> usize {
        self.panes
            .values()
            .filter_map(|p| p.agent.as_deref())
            .filter(|a| a.links.archived)
            .filter(|a| {
                a.archived_from == Some(ws)
                    || a.spec
                        .cwd
                        .as_deref()
                        .is_some_and(|cwd| cwd.starts_with(dir))
            })
            .count()
    }

    pub(super) fn thread_action(
        &mut self,
        pane: PaneId,
        expected_agent: &str,
        action: ThreadAction,
    ) -> Result<(), String> {
        if self.agent_mut(pane)?.id != expected_agent {
            return Err("this pane now belongs to another thread".into());
        }
        if self.change_thread(pane, action)? {
            self.publish_state();
        }
        Ok(())
    }

    fn change_thread(&mut self, pane: PaneId, action: ThreadAction) -> Result<bool, String> {
        let now = self.wall_ms();
        let workspace = self.ws_of(pane);
        let agent = self.agent_mut(pane)?;
        let mut next = agent.links.clone();
        let mut archiving = false;
        let mut restoring = false;
        match action {
            ThreadAction::Settle | ThreadAction::Archive => {
                if next.archived {
                    return Err("restore the archived thread first".into());
                }
                if !agent.can_put_aside() {
                    return Err(
                        "wait for the thread to finish or resume it before putting it aside".into(),
                    );
                }
                archiving = action == ThreadAction::Archive;
                next.archived = archiving;
                next.settled = !archiving;
            }
            ThreadAction::Restore if next.settled || next.archived => {
                restoring = next.archived;
                next.archived = false;
                next.settled = false;
                next.last_activity_ms = Some(now);
            }
            ThreadAction::Restore => return Ok(false),
            ThreadAction::Pin => next.pinned = true,
            ThreadAction::Unpin => next.pinned = false,
        }
        if next == agent.links {
            return Ok(false);
        }
        let workspace = if archiving {
            Some(workspace.ok_or("the thread has no active workspace")?)
        } else {
            None
        };
        let id = agent.id.clone();
        let json = serde_json::to_string(&next).map_err(|e| e.to_string())?;
        if !self
            .store
            .as_mut()
            .is_some_and(|store| store.set_links(&id, &json))
        {
            return Err("could not save the thread state".into());
        }

        let agent = self.agent_mut(pane)?;
        agent.links = next;
        if let Some(wi) = workspace {
            // Clear input and drop late events from the just-stopped process.
            agent.generation += 1;
            agent.kill();
            agent.editor = Default::default();
            agent.relaunch = false;
            let ws = self.workspaces[wi].id;
            self.agent_mut(pane)?.archived_from = Some(ws);
            if let Some(workspace) = self.detach_pane(pane, wi) {
                self.archived_workspaces.insert(ws, workspace);
            }
        } else if restoring {
            self.restore_thread_layout(pane);
        }
        if matches!(action, ThreadAction::Settle | ThreadAction::Archive) {
            let session = self
                .panes
                .get_mut(&pane)
                .expect("the agent pane is still kept");
            session.ring = None;
            if session.state != AgentState::Exited {
                session.state = AgentState::Done;
            }
            session.working = false;
            if archiving {
                // Its worktree ports are free for others until it runs again.
                session.worktree_env = None;
            }
        }
        Ok(true)
    }

    fn restore_thread_layout(&mut self, pane: PaneId) {
        let origin = self
            .agent_mut(pane)
            .ok()
            .and_then(|a| a.archived_from.take());
        if let Some(wi) = origin.and_then(|id| self.workspaces.iter().position(|w| w.id == id)) {
            self.continue_split(wi, self.workspaces[wi].focus, pane);
        } else if let Some(mut ws) = origin.and_then(|id| self.archived_workspaces.remove(&id)) {
            ws.root = Node::Leaf(pane);
            ws.focus = pane;
            self.workspaces.push(ws);
        } else {
            let (rows, cols) = self.panes[&pane].size;
            self.add_workspace(
                pane,
                None,
                Rect::new(0, 0, cols.saturating_add(2), rows.saturating_add(2)),
            );
        }
        if self.focused.is_none() {
            self.focused = Some(pane);
        }
    }

    /// The caller publishes once with the rest of the periodic state.
    pub(super) fn threads_due(&mut self) {
        let settle = u64::from(self.cfg.agents.settle_after_days) * DAY_MS;
        let archive = u64::from(self.cfg.agents.archive_after_days) * DAY_MS;
        if self.store.is_none() || (settle == 0 && archive == 0) {
            return;
        }
        let now = self.wall_ms();
        let due: Vec<_> = self
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(i, _)| self.ws_panes(i))
            .filter_map(|pane| {
                let p = self.panes.get(&pane)?;
                let a = p.agent.as_deref()?;
                if !a.can_put_aside()
                    || p.ring
                        .as_ref()
                        .is_some_and(|r| r.kind == crate::proto::RingKind::Attention)
                {
                    return None;
                }
                let idle = now.saturating_sub(a.links.last_activity_ms?);
                if archive != 0 && idle >= archive && !a.links.pinned {
                    Some((pane, ThreadAction::Archive))
                } else if settle != 0 && idle >= settle && !a.links.settled {
                    Some((pane, ThreadAction::Settle))
                } else {
                    None
                }
            })
            .collect();
        for (pane, action) in due {
            let _ = self.change_thread(pane, action);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::proto::{Command, SearchReq};
    use crate::server::agent_panes::tests::Harness;

    fn act(h: &mut Harness, pane: PaneId, action: ThreadAction) -> Result<(), String> {
        let agent = h.server.panes[&pane].agent.as_deref().unwrap().id.clone();
        h.server.thread_action(pane, &agent, action)
    }

    fn turn(h: &mut Harness, pane: PaneId, text: &str) {
        h.server.agent_prompt(pane, text).unwrap();
        h.pump("the turn", |s| {
            !s.panes[&pane].agent.as_deref().unwrap().busy
        });
    }

    fn meta(h: &Harness, pane: PaneId) -> crate::proto::AgentMeta {
        h.server.panes[&pane].meta().agent.unwrap()
    }

    fn pane_of(h: &Harness, agent: &str) -> PaneId {
        *h.server
            .panes
            .iter()
            .find(|(_, p)| p.agent.as_deref().is_some_and(|a| a.id == agent))
            .unwrap()
            .0
    }

    fn found(h: &mut Harness, words: &str) -> serde_json::Value {
        let req: SearchReq = serde_json::from_value(json!({ "query": words })).unwrap();
        h.server.search(req)
    }

    #[test]
    fn a_settled_thread_stays_in_place_until_the_next_prompt() {
        let mut h = Harness::with_store("settle");
        let pane = h.new_agent();
        turn(&mut h, pane, "hello");
        act(&mut h, pane, ThreadAction::Settle).unwrap();
        assert!(meta(&h, pane).settled && !meta(&h, pane).archived);
        assert!(h.server.ws_of(pane).is_some());
        turn(&mut h, pane, "again");
        assert!(!meta(&h, pane).settled);
    }

    #[test]
    fn an_archived_thread_leaves_the_layout_and_comes_back() {
        let mut h = Harness::with_store("archive");
        let pane = h.new_agent();
        turn(&mut h, pane, "findable walrus");
        let wi = h.server.ws_of(pane).unwrap();
        let ws = h.server.workspaces[wi].id;
        h.server.workspaces[wi].name = Some("kept".into());
        act(&mut h, pane, ThreadAction::Archive).unwrap();
        assert!(h.server.ws_of(pane).is_none());
        assert!(meta(&h, pane).archived);
        assert!(!h.server.panes[&pane].agent.as_deref().unwrap().running());
        assert_eq!(
            h.server.agent_prompt(pane, "no").unwrap_err(),
            "restore the archived thread first"
        );
        assert!(act(&mut h, pane, ThreadAction::Settle).is_err());
        let hit = found(&mut h, "walrus")["results"][0].clone();
        assert_eq!(hit["pane"], pane);
        assert_eq!(hit["archived"], true);
        assert_eq!(hit["workspace"], serde_json::Value::Null);

        act(&mut h, pane, ThreadAction::Restore).unwrap();
        let wi = h.server.ws_of(pane).unwrap();
        assert_eq!(h.server.workspaces[wi].id, ws);
        assert_eq!(h.server.workspaces[wi].name.as_deref(), Some("kept"));
        assert!(!meta(&h, pane).archived);
        assert!(h.server.archived_workspaces.is_empty());
        turn(&mut h, pane, "back");
    }

    #[test]
    fn an_archived_thread_survives_a_restart_and_can_be_closed() {
        let mut h = Harness::with_store("archive-restart");
        let pane = h.new_agent();
        turn(&mut h, pane, "findable narwhal");
        let id = h.server.panes[&pane].agent.as_deref().unwrap().id.clone();
        act(&mut h, pane, ThreadAction::Archive).unwrap();
        let mut h = h.restart();
        let pane = pane_of(&h, &id);
        assert!(meta(&h, pane).archived);
        assert!(h.server.ws_of(pane).is_none());
        assert!(!h.server.panes[&pane].agent.as_deref().unwrap().running());
        act(&mut h, pane, ThreadAction::Restore).unwrap();
        assert!(h.server.ws_of(pane).is_some());
        act(&mut h, pane, ThreadAction::Archive).unwrap();
        h.server.close_pane(pane);
        assert!(!h.server.panes.contains_key(&pane));
        assert!(h.server.archived_workspaces.is_empty());
        assert!(h.restart().server.panes.is_empty());
    }

    #[test]
    fn idle_days_settle_then_archive_but_never_a_pinned_thread() {
        let mut h = Harness::with_store("idle");
        h.server.clock = Some(10 * DAY_MS);
        let plain = h.new_agent();
        let pinned = h.new_agent();
        turn(&mut h, plain, "one");
        turn(&mut h, pinned, "two");
        act(&mut h, pinned, ThreadAction::Pin).unwrap();

        // Off by default.
        h.server.clock = Some(100 * DAY_MS);
        h.server.threads_due();
        assert!(!meta(&h, plain).settled && !meta(&h, plain).archived);

        h.server.cfg.agents.settle_after_days = 3;
        h.server.cfg.agents.archive_after_days = 7;
        h.server.clock = Some(13 * DAY_MS - 1);
        h.server.threads_due();
        assert!(!meta(&h, plain).settled);
        h.server.clock = Some(13 * DAY_MS);
        h.server.threads_due();
        assert!(meta(&h, plain).settled && meta(&h, pinned).settled);
        h.server.clock = Some(17 * DAY_MS);
        h.server.threads_due();
        assert!(meta(&h, plain).archived);
        assert!(!meta(&h, pinned).archived);

        // Restoring counts as activity: it is not put away again at once.
        act(&mut h, plain, ThreadAction::Restore).unwrap();
        h.server.threads_due();
        assert!(!meta(&h, plain).settled && !meta(&h, plain).archived);
    }

    #[test]
    fn closing_an_archived_pane_with_queued_output_does_not_panic() {
        let mut h = Harness::with_store("archive-flush");
        let pane = h.new_agent();
        turn(&mut h, pane, "hello");
        act(&mut h, pane, ThreadAction::Archive).unwrap();
        assert!(h.server.trust_folder(pane).is_err());
        h.attach_as(1, false);
        h.server.agents_purge(Some(pane)).unwrap();
        h.server.close_pane(pane);
        h.server.flush_streams(std::time::Instant::now());
        assert!(!h.server.panes.contains_key(&pane));
    }

    #[test]
    fn an_archived_thread_is_still_listed_and_guards_its_folder() {
        let mut h = Harness::with_store("archive-list");
        let pane = h.new_agent();
        turn(&mut h, pane, "hello");
        let ws = h.server.workspaces[h.server.ws_of(pane).unwrap()].id;
        let dir = h.server.panes[&pane]
            .agent
            .as_deref()
            .unwrap()
            .spec
            .workdir()
            .unwrap();
        assert_eq!(h.server.archived_in(ws, &dir), 0);
        act(&mut h, pane, ThreadAction::Archive).unwrap();
        assert_eq!(
            h.server.archived_in(ws, std::path::Path::new("/elsewhere")),
            1
        );
        let list = h.server.request(crate::proto::Request::List);
        assert_eq!(list["panes"][0]["id"], pane, "{list}");
        assert_eq!(list["panes"][0]["archived"], true);
    }

    #[test]
    fn panes_and_stale_agent_ids_cannot_change_a_thread() {
        let mut h = Harness::with_store("thread-guard");
        let pane = h.new_agent();
        turn(&mut h, pane, "hello");
        let agent = h.server.panes[&pane].agent.as_deref().unwrap().id.clone();
        h.attach_as(1, true);
        let command = |agent: &str| Command::AgentThread {
            pane,
            agent: agent.into(),
            action: ThreadAction::Archive,
        };
        assert!(h.server.command(1, command(&agent)).is_err());
        assert!(
            h.server
                .thread_action(pane, "other", ThreadAction::Archive)
                .is_err()
        );
        assert!(!meta(&h, pane).archived);
        h.attach_as(2, false);
        h.server.command(2, command(&agent)).unwrap();
        assert!(meta(&h, pane).archived);
    }
}
