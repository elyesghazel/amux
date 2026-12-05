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
        // The brief turn is perch's, not the room's (#36).
        self.room_stop(pane);
        let agent = self.active_agent_mut(pane)?;
        if agent.codex_fork.is_some() {
            return Err(
                "wait for Codex to confirm the fork before asking for a handoff brief".into(),
            );
        }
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

    /// Stop pressed during the brief turn: no brief from it. With no turn
    /// running yet (Codex still starting: its queued brief prompt is gone)
    /// no turn will end it, so it ends now.
    pub(super) fn brief_stopped(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        if let Some(Brief {
            phase: BriefPhase::Writing { stopped, .. },
            ..
        }) = agent.brief.as_mut()
        {
            *stopped = true;
        }
        if agent.brief_writing() && !agent.turn_running() {
            agent.busy = false;
            agent.brief = None;
            let events = vec![json!({"kind": "brief", "state": "failed", "reason": "stopped"})];
            self.agent_emit(pane, events.clone());
            self.agent_state(pane, &events, true);
        }
    }

    /// Check that agent pane `from` has a brief to continue from, before the
    /// new thread starts.
    pub(super) fn continue_source(&mut self, from: PaneId) -> Result<(), String> {
        let agent = self.active_agent_mut(from)?;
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use serde_json::Value;

    use super::super::agent::{AgentPane, Line};
    use super::super::agent_panes::tests::{Harness, fake_preset};
    use crate::layout::PaneId;
    use crate::proto::{AgentDecision, AgentState, Area, Command};

    /// A harness whose agent presets are only the fake ones, plus fakes whose
    /// brief turn asks for a tool or takes a while.
    fn harness(name: &str, store: bool) -> Harness {
        let mut h = if store {
            Harness::with_store(name)
        } else {
            Harness::new(name)
        };
        h.server
            .cfg
            .presets
            .retain(|p| p.agent.is_none() || p.name.starts_with("fake"));
        let log = h.dir.join("fake.log");
        for (name, key, value) in [
            ("fake-brief-tool", "FAKE_BRIEF", "tool"),
            ("fake-brief-slow", "FAKE_BRIEF_DELAY", "1"),
            ("fake-brief-limit", "FAKE_BRIEF", "limit"),
        ] {
            let mut preset = fake_preset(&log);
            preset.name = name.into();
            preset.env.insert(key.into(), value.into());
            h.server.cfg.presets.push(preset);
        }
        h
    }

    fn agent(h: &Harness, pane: PaneId) -> &AgentPane {
        h.server.panes[&pane].agent.as_deref().unwrap()
    }

    /// What the fakes logged under `key`, in order.
    fn log(h: &Harness, key: &str) -> Vec<Value> {
        std::fs::read_to_string(h.dir.join("fake.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter_map(|v| v.get(key).cloned())
            .collect()
    }

    fn new_agent(h: &mut Harness, client: u64, cmd: NewAgent) -> Result<PaneId, String> {
        let before = h.server.panes.keys().max().copied();
        h.server.command(
            client,
            Command::NewAgent {
                provider: None,
                preset: Some(cmd.preset.into()),
                cwd: Some(cmd.cwd.unwrap_or_else(|| h.dir.clone())),
                cwd_from: None,
                model: None,
                effort: None,
                prompt: cmd.prompt.map(String::from),
                area: Area {
                    width: 120,
                    height: 40,
                },
                permission_mode: cmd.mode.map(String::from),
                confirm_bypass: cmd.confirm,
                continue_from: cmd.from,
                chat: None,
            },
        )?;
        let after = h.server.panes.keys().max().copied();
        assert_ne!(before, after, "a pane was started");
        Ok(after.unwrap())
    }

    #[derive(Default)]
    struct NewAgent {
        preset: &'static str,
        cwd: Option<PathBuf>,
        prompt: Option<&'static str>,
        mode: Option<&'static str>,
        confirm: bool,
        from: Option<PaneId>,
    }

    fn fake(preset: &'static str) -> NewAgent {
        NewAgent {
            preset,
            ..NewAgent::default()
        }
    }

    fn brief(h: &mut Harness, client: u64, pane: PaneId) -> Result<(), String> {
        h.server.command(client, Command::AgentBrief { pane })
    }

    fn ready(h: &mut Harness, pane: PaneId) -> String {
        h.pump("the brief", |s| {
            s.panes[&pane]
                .agent
                .as_deref()
                .unwrap()
                .brief_ready()
                .is_some()
        });
        agent(h, pane).brief_ready().unwrap().to_string()
    }

    fn briefs(h: &Harness, pane: PaneId) -> Vec<Value> {
        h.events(pane)
            .into_iter()
            .filter(|e| e["kind"] == "brief")
            .collect()
    }

    fn prompt_and_wait(h: &mut Harness, pane: PaneId, text: &str) {
        h.server.agent_prompt(pane, text).unwrap();
        h.pump("the turn", |s| {
            let a = s.panes[&pane].agent.as_deref().unwrap();
            !a.busy && s.panes[&pane].state == AgentState::Done
        });
    }

    #[test]
    fn the_offer_comes_from_the_config_and_the_reported_context() {
        let mut h = harness("continue-offer", false);
        let pane = new_agent(&mut h, 0, fake("fake-agent")).unwrap();
        let meta = |h: &Harness| h.server.panes[&pane].meta().agent.unwrap();
        assert_eq!(meta(&h).continue_at, Some(70));
        // 69% of the fake's 200k window: below the threshold.
        prompt_and_wait(&mut h, pane, "meter 138000");
        let m = meta(&h).meters;
        assert_eq!(m.context_tokens, Some(138000));
        assert_eq!(m.context_window, Some(200000));
        // 75%: at or above it.
        prompt_and_wait(&mut h, pane, "meter 150000");
        assert_eq!(meta(&h).meters.context_tokens, Some(150000));
        let json = serde_json::to_value(meta(&h)).unwrap();
        assert_eq!(json["continue_at"], 70);
        assert!(json.get("brief").is_none() && json.get("settled").is_none());

        // `handoff_at = 0` turns the offer off for every agent pane.
        let mut cfg = h.server.cfg.clone();
        cfg.agents.handoff_at = 0;
        h.server.update_config(cfg.clone());
        assert_eq!(meta(&h).continue_at, None);
        cfg.agents.handoff_at = 250;
        h.server.update_config(cfg);
        assert_eq!(meta(&h).continue_at, Some(100));
    }

    #[test]
    fn the_brief_waits_for_a_running_turn_and_never_interrupts_it() {
        let mut h = harness("continue-wait", false);
        let pane = new_agent(&mut h, 0, fake("fake-agent")).unwrap();
        h.server.agent_prompt(pane, "hang").unwrap();
        h.pump("permission", |s| {
            !s.panes[&pane].agent.as_deref().unwrap().pending.is_empty()
        });
        brief(&mut h, 0, pane).unwrap();
        assert!(agent(&h, pane).brief_waiting());
        assert_eq!(
            h.server.panes[&pane]
                .meta()
                .agent
                .unwrap()
                .brief
                .unwrap()
                .state,
            "waiting"
        );
        // Asking twice changes nothing.
        brief(&mut h, 0, pane).unwrap();
        assert_eq!(briefs(&h, pane).len(), 1);
        assert!(
            log(&h, "brief").is_empty(),
            "no brief prompt during the turn"
        );

        // The turn goes on and ends as it would have.
        let request = agent(&h, pane).pending[0].meta.request_id.clone();
        h.server
            .agent_answer(pane, &request, None, AgentDecision::Allow, None, None)
            .unwrap();
        let text = ready(&mut h, pane);
        assert!(text.starts_with("Continue: fake timing diagram"), "{text}");
        assert!(text.contains("## Pitfalls"));
        assert!(h.dir.join("never").exists(), "the running turn's tool ran");
        assert!(log(&h, "interrupt").is_empty(), "nothing was interrupted");
        assert_eq!(log(&h, "brief").len(), 1);

        // In order: the turn's own end, then the brief turn.
        let kinds: Vec<String> = h
            .events(pane)
            .iter()
            .filter(|e| matches!(e["kind"].as_str(), Some("turn_end" | "brief" | "user")))
            .map(|e| format!("{}:{}", e["kind"], e["state"].as_str().unwrap_or("")))
            .collect();
        assert_eq!(
            kinds,
            [
                "\"user\":",
                "\"brief\":waiting",
                "\"turn_end\":",
                "\"brief\":writing",
                "\"turn_end\":",
                "\"brief\":ready"
            ]
        );
        // The brief prompt is perch's, not recorded as the person's.
        assert!(
            !h.events(pane)
                .iter()
                .any(|e| e["kind"] == "user" && e["text"].as_str().unwrap().contains("handoff"))
        );
        let meta = h.server.panes[&pane].meta().agent.unwrap().brief.unwrap();
        assert_eq!(meta.state, "ready");
        assert_eq!(meta.text.as_deref(), Some(text.as_str()));
        let event = briefs(&h, pane).pop().unwrap();
        assert_eq!(meta.event, event["id"].as_u64());
        assert_eq!(event["text"], text.as_str());
        let ring = h.server.panes[&pane].ring.clone().unwrap();
        assert_eq!(ring.message, "handoff brief ready");
    }

    #[test]
    fn tools_are_denied_while_the_brief_is_written() {
        let mut h = harness("continue-tools", false);
        let pane = new_agent(&mut h, 0, fake("fake-brief-tool")).unwrap();
        brief(&mut h, 0, pane).unwrap();
        let text = ready(&mut h, pane);
        assert!(text.contains("## Goal"));
        let answers = log(&h, "answer");
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0]["response"]["behavior"], "deny");
        assert!(
            answers[0]["response"]["message"]
                .as_str()
                .unwrap()
                .contains("handoff brief")
        );
        assert!(!h.dir.join("brief-tool").exists());
        assert!(
            agent(&h, pane).pending.is_empty(),
            "nothing waited on a person"
        );
    }

    #[test]
    fn prompts_wait_for_the_brief_and_cancel_one_still_waiting() {
        let mut h = harness("continue-prompts", false);
        let pane = new_agent(&mut h, 0, fake("fake-brief-slow")).unwrap();
        brief(&mut h, 0, pane).unwrap();
        assert!(agent(&h, pane).brief_writing());
        let refused = h.server.agent_prompt(pane, "something else").unwrap_err();
        assert!(refused.contains("writing its handoff brief"), "{refused}");
        // Typed into the terminal view: refused the same way.
        h.server
            .client_input(0, pane, b"something else\r", std::time::Instant::now());
        ready(&mut h, pane);
        assert!(
            !log(&h, "prompt")
                .iter()
                .any(|p| p.as_str() == Some("something else"))
        );

        // A prompt after the brief is ready drops it: the thread goes on.
        prompt_and_wait(&mut h, pane, "going on here");
        assert!(agent(&h, pane).brief.is_none());

        // A prompt while the brief waits for the turn cancels it.
        h.server.agent_prompt(pane, "hang").unwrap();
        h.pump("permission", |s| {
            !s.panes[&pane].agent.as_deref().unwrap().pending.is_empty()
        });
        brief(&mut h, 0, pane).unwrap();
        h.server.agent_prompt(pane, "never mind").unwrap();
        assert!(agent(&h, pane).brief.is_none());
        let last = briefs(&h, pane).pop().unwrap();
        assert_eq!(last["state"], "cancelled");
    }

    #[test]
    fn stopping_the_brief_turn_gives_no_brief() {
        let mut h = harness("continue-stop", false);
        let pane = new_agent(&mut h, 0, fake("fake-brief-slow")).unwrap();
        brief(&mut h, 0, pane).unwrap();
        h.server
            .command(0, Command::AgentInterrupt { pane })
            .unwrap();
        h.pump("the turn", |s| {
            s.panes[&pane].agent.as_deref().unwrap().brief.is_none()
        });
        let last = briefs(&h, pane).pop().unwrap();
        assert_eq!(last["state"], "failed");
        assert_eq!(last["reason"], "stopped");
        assert!(h.server.panes[&pane].meta().agent.unwrap().brief.is_none());
    }

    #[test]
    fn a_brief_turn_that_hits_a_limit_gives_no_brief() {
        let mut h = harness("continue-limit", false);
        let pane = new_agent(&mut h, 0, fake("fake-brief-limit")).unwrap();
        brief(&mut h, 0, pane).unwrap();
        h.pump("the turn", |s| {
            s.panes[&pane].agent.as_deref().unwrap().brief.is_none()
        });
        let last = briefs(&h, pane).pop().unwrap();
        assert_eq!(last["state"], "failed");
        assert_eq!(last["reason"], "the agent stopped at a usage limit");
    }

    #[test]
    fn stopping_a_brief_codex_has_not_started_ends_it_at_once() {
        let mut h = harness("continue-codex-stop", false);
        let pane = h.new_codex(None);
        // Codex is still starting: the brief prompt waits in its queue.
        brief(&mut h, 0, pane).unwrap();
        assert!(agent(&h, pane).brief_writing());
        h.server
            .command(0, Command::AgentInterrupt { pane })
            .unwrap();
        assert!(agent(&h, pane).brief.is_none(), "no turn would end it");
        assert!(!agent(&h, pane).busy);
        assert_eq!(briefs(&h, pane).pop().unwrap()["reason"], "stopped");
        h.pump("codex ready", |s| {
            s.panes[&pane]
                .agent
                .as_deref()
                .unwrap()
                .session_id
                .is_some()
        });
        // Prompts go through again, and the brief prompt never went out.
        prompt_and_wait(&mut h, pane, "after the stop");
        assert!(log(&h, "brief").is_empty());
    }

    #[test]
    fn an_oversized_brief_starts_nothing_and_keeps_the_brief() {
        let mut h = harness("continue-prompt-fails", false);
        let old = new_agent(&mut h, 0, fake("fake-agent")).unwrap();
        prompt_and_wait(&mut h, old, "the first task");
        brief(&mut h, 0, old).unwrap();
        ready(&mut h, old);
        // An oversized first prompt is refused before anything starts.
        let panes = h.server.panes.len();
        let huge: &'static str =
            Box::leak("x".repeat(super::agent::MAX_PROMPT + 1).into_boxed_str());
        let cmd = NewAgent {
            prompt: Some(huge),
            from: Some(old),
            ..fake("fake-agent")
        };
        assert!(new_agent(&mut h, 0, cmd).is_err());
        assert_eq!(h.server.panes.len(), panes);
        assert!(agent(&h, old).brief_ready().is_some());
    }

    #[test]
    fn continuing_links_both_threads_and_settles_the_old_one() {
        let mut h = harness("continue-link", true);
        let old = new_agent(&mut h, 0, fake("fake-agent")).unwrap();
        prompt_and_wait(&mut h, old, "the first task");
        // No brief yet: nothing to continue from, and nothing starts.
        let panes = h.server.panes.len();
        let no_brief = NewAgent {
            prompt: Some("go on"),
            from: Some(old),
            ..fake("fake-agent")
        };
        assert!(new_agent(&mut h, 0, no_brief).is_err());
        assert_eq!(h.server.panes.len(), panes);

        brief(&mut h, 0, old).unwrap();
        ready(&mut h, old);
        // A continued thread needs its prompt.
        let empty = NewAgent {
            from: Some(old),
            ..fake("fake-agent")
        };
        assert!(new_agent(&mut h, 0, empty).is_err());
        assert_eq!(h.server.panes.len(), panes);

        let edited = "Continue: the first task, edited by the person";
        let new = new_agent(
            &mut h,
            0,
            NewAgent {
                prompt: Some(edited),
                from: Some(old),
                ..fake("fake-agent")
            },
        )
        .unwrap();
        // Same folder: next to the old thread, in its workspace.
        assert_eq!(h.server.ws_of(new), h.server.ws_of(old));
        let (old_id, new_id) = (agent(&h, old).id.clone(), agent(&h, new).id.clone());
        let old_meta = h.server.panes[&old].meta().agent.unwrap();
        assert!(old_meta.settled && old_meta.brief.is_none());
        assert_eq!(old_meta.continued_to.unwrap().agent, new_id);
        let new_meta = h.server.panes[&new].meta().agent.unwrap();
        assert_eq!(new_meta.continued_from.unwrap().agent, old_id);
        assert!(!new_meta.settled);
        assert!(h.server.panes[&old].ring.is_none());
        let last = h.events(old).pop().unwrap();
        assert_eq!(last["kind"], "continued_to");
        assert_eq!(last["agent"], new_id.as_str());
        let firsts: Vec<Value> = h
            .events(new)
            .into_iter()
            .filter(|e| matches!(e["kind"].as_str(), Some("continued_from" | "user")))
            .collect();
        assert_eq!(firsts[0]["kind"], "continued_from");
        assert_eq!(firsts[0]["agent"], old_id.as_str());
        assert_eq!(firsts[1]["kind"], "user");
        assert_eq!(firsts[1]["text"], edited);
        h.pump("the new thread's turn", |s| {
            s.panes[&new].state == AgentState::Done
        });
        assert!(log(&h, "prompt").iter().any(|p| p.as_str() == Some(edited)));

        // The brief was used up: a second continuation has none.
        let again = NewAgent {
            prompt: Some("again"),
            from: Some(old),
            ..fake("fake-agent")
        };
        assert!(new_agent(&mut h, 0, again).is_err());

        // The links survive a restart.
        let h2 = h.restart();
        let by_id = |h: &Harness, id: &str| {
            h.server
                .panes
                .iter()
                .find(|(_, p)| p.agent.as_deref().is_some_and(|a| a.id == id))
                .map(|(pane, _)| *pane)
                .unwrap()
        };
        let mut h = h2;
        let (old, new) = (by_id(&h, &old_id), by_id(&h, &new_id));
        let old_meta = h.server.panes[&old].meta().agent.unwrap();
        assert!(old_meta.settled);
        assert_eq!(old_meta.continued_to.unwrap().agent, new_id);
        assert_eq!(
            h.server.panes[&new]
                .meta()
                .agent
                .unwrap()
                .continued_from
                .unwrap()
                .agent,
            old_id
        );
        // A prompt makes the old thread active again; the link stays.
        h.server.agent_prompt(old, "one more thing").unwrap();
        let old_meta = h.server.panes[&old].meta().agent.unwrap();
        assert!(!old_meta.settled);
        assert!(old_meta.continued_to.is_some());
    }

    #[test]
    fn another_folder_gets_a_workspace_of_its_own() {
        let mut h = harness("continue-folder", false);
        let old = new_agent(&mut h, 0, fake("fake-agent")).unwrap();
        brief(&mut h, 0, old).unwrap();
        ready(&mut h, old);
        let other = h.dir.join("other");
        std::fs::create_dir(&other).unwrap();
        let new = new_agent(
            &mut h,
            0,
            NewAgent {
                cwd: Some(other),
                prompt: Some("go on elsewhere"),
                from: Some(old),
                ..fake("fake-agent")
            },
        )
        .unwrap();
        assert_ne!(h.server.ws_of(new), h.server.ws_of(old));
        assert!(agent(&h, old).links.settled);
    }

    #[test]
    fn no_mode_is_carried_over_by_the_daemon() {
        let mut h = harness("continue-mode", false);
        let old = new_agent(
            &mut h,
            0,
            NewAgent {
                mode: Some("bypassPermissions"),
                confirm: true,
                ..fake("fake-agent")
            },
        )
        .unwrap();
        assert_eq!(agent(&h, old).spec.permission_mode, "bypassPermissions");
        brief(&mut h, 0, old).unwrap();
        ready(&mut h, old);
        // Bypass again without the confirm: refused, nothing starts.
        let panes = h.server.panes.len();
        let unconfirmed = NewAgent {
            prompt: Some("go on"),
            mode: Some("bypassPermissions"),
            from: Some(old),
            ..fake("fake-agent")
        };
        assert!(new_agent(&mut h, 0, unconfirmed).is_err());
        assert_eq!(h.server.panes.len(), panes);
        assert!(
            agent(&h, old).brief_ready().is_some(),
            "the brief is still there"
        );
        // No mode sent: the preset's, never the old thread's.
        let new = new_agent(
            &mut h,
            0,
            NewAgent {
                prompt: Some("go on"),
                from: Some(old),
                ..fake("fake-agent")
            },
        )
        .unwrap();
        assert_eq!(agent(&h, new).spec.permission_mode, "default");
        h.pump("the new thread's turn", |s| {
            s.panes[&new].state == AgentState::Done
        });
        let argvs = log(&h, "argv");
        let bypass = |argv: &Value| {
            argv.as_array()
                .unwrap()
                .iter()
                .any(|a| a == "bypassPermissions")
        };
        assert_eq!(argvs.len(), 2);
        assert!(bypass(&argvs[0]), "the old thread runs in Bypass");
        assert!(
            !bypass(&argvs[1]),
            "the new thread's process runs without it"
        );
    }

    #[test]
    fn clients_inside_panes_cannot_ask_for_a_brief_or_continue() {
        let mut h = harness("continue-in-pane", false);
        let old = new_agent(&mut h, 0, fake("fake-agent")).unwrap();
        h.attach_as(7, true);
        let refused = brief(&mut h, 7, old).unwrap_err();
        assert!(refused.contains("inside a perch pane"), "{refused}");
        assert!(agent(&h, old).brief.is_none());
        assert!(log(&h, "brief").is_empty());

        h.attach_as(8, false);
        brief(&mut h, 8, old).unwrap();
        ready(&mut h, old);
        let panes = h.server.panes.len();
        let from_pane = NewAgent {
            prompt: Some("go on"),
            from: Some(old),
            ..fake("fake-agent")
        };
        assert!(new_agent(&mut h, 7, from_pane).is_err());
        assert_eq!(h.server.panes.len(), panes);
        assert!(!agent(&h, old).links.settled);
    }

    #[test]
    fn a_parked_agent_is_not_asked_for_a_brief() {
        let mut h = harness("continue-limit", false);
        let pane = new_agent(&mut h, 0, fake("fake-agent")).unwrap();
        h.server.agent_prompt(pane, "limit").unwrap();
        h.pump("usage limit", |s| {
            s.panes[&pane].agent.as_deref().unwrap().limit.is_some()
        });
        let refused = brief(&mut h, 0, pane).unwrap_err();
        assert!(refused.contains("usage limit"), "{refused}");
        assert!(log(&h, "brief").is_empty());
    }

    #[test]
    fn a_native_codex_fork_branches_at_the_selected_turn() {
        let mut h = harness("native-codex-fork", true);
        let source = h.new_codex(None);
        prompt_and_wait(&mut h, source, "first");
        prompt_and_wait(&mut h, source, "second");

        let source_events = h.events(source);
        let first = source_events
            .iter()
            .find(|e| e.get("codex_turn").is_some())
            .unwrap();
        let second = source_events
            .iter()
            .find(|e| e["kind"] == "user" && e["text"] == "second")
            .unwrap();
        let original_id = agent(&h, source).session_id.clone().unwrap();
        let source_agent = agent(&h, source).id.clone();
        let branch = |event: &Value, replacement: Option<&str>, revert_files| Command::AgentFork {
            pane: source,
            agent: source_agent.clone(),
            event: event["id"].as_u64().unwrap(),
            replacement: replacement.map(str::to_string),
            revert_files,
        };
        h.attach_as(7, true);
        let denied = h.server.command(7, branch(first, None, false)).unwrap_err();
        assert!(denied.contains("inside a perch pane"), "{denied}");
        let denied = h.server.command(0, branch(first, None, true)).unwrap_err();
        assert!(denied.contains("no file checkpoint"), "{denied}");
        assert_eq!(h.server.panes.len(), 1);
        h.server.command(0, branch(first, None, false)).unwrap();
        let copy = h.server.focused.unwrap();
        assert_ne!(copy, source);
        h.pump("verified fork", |s| {
            s.panes[&copy].agent.as_ref().unwrap().session_id.is_some()
        });
        let copied = h.events(copy);
        assert!(
            copied
                .iter()
                .any(|e| e["kind"] == "user" && e["text"] == "first")
        );
        assert!(!copied.iter().any(|e| e["text"] == "second"));
        assert!(h.server.panes[&copy].reply.is_none());
        let denied = h.server.command(0, branch(first, None, true)).unwrap_err();
        assert!(
            denied.contains("another thread shares this folder"),
            "{denied}"
        );
        assert_eq!(h.server.panes.len(), 2);

        h.server
            .command(0, branch(second, Some("edited"), false))
            .unwrap();
        let edit = h.server.focused.unwrap();
        assert_ne!(edit, source);
        assert_ne!(edit, copy);
        h.pump("replacement finishes", |s| {
            s.panes[&edit].state == AgentState::Done
        });
        let edited = h.events(edit);
        assert!(
            edited
                .iter()
                .any(|e| e["kind"] == "user" && e["text"] == "first")
        );
        assert!(
            edited
                .iter()
                .any(|e| e["kind"] == "user" && e["text"] == "edited")
        );
        assert!(!edited.iter().any(|e| e["text"] == "second"));
        assert!(edited.iter().any(|e| {
            e["kind"] == "notice" && e["text"].as_str().is_some_and(|t| t.ends_with("\nedited"))
        }));
        prompt_and_wait(&mut h, copy, "branch");
        prompt_and_wait(&mut h, source, "original");

        let copy_id = agent(&h, copy).session_id.as_deref().unwrap();
        assert_ne!(copy_id, original_id);
        assert_eq!(
            agent(&h, source).session_id.as_deref(),
            Some(original_id.as_str())
        );
        let requests: Vec<_> = std::fs::read_to_string(h.dir.join("fake.log"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect();
        let request = requests
            .iter()
            .find(|msg| msg["request"] == "thread/fork")
            .unwrap();
        assert_eq!(request["params"]["threadId"], original_id);
        assert_eq!(request["params"]["lastTurnId"], first["codex_turn"]["turn"]);
        assert_eq!(request["params"]["excludeTurns"], false);

        let turns: Vec<_> = std::fs::read_to_string(h.dir.join("fake.log.turns"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect();
        let prompts = |id: &str| {
            turns
                .iter()
                .filter(|entry| entry["thread"] == id)
                .map(|entry| {
                    entry["turn"]["items"][0]["content"][0]["text"]
                        .as_str()
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(prompts(&original_id), ["first", "second", "original"]);
        assert_eq!(prompts(copy_id), ["first", "branch"]);
        let edit_id = agent(&h, edit).session_id.as_deref().unwrap();
        assert_ne!(edit_id, original_id);
        assert_eq!(prompts(edit_id), ["first", "edited"]);
    }

    #[test]
    fn a_codex_fork_that_is_never_confirmed_gives_up() {
        let mut h = harness("stalled-codex-fork", true);
        let source = h.new_codex(None);
        prompt_and_wait(&mut h, source, "first");
        let events = h.events(source);
        let first = events
            .iter()
            .find(|e| e.get("codex_turn").is_some())
            .unwrap();
        let source_agent = agent(&h, source).id.clone();
        for oversize in [true, false] {
            let command = Command::AgentFork {
                pane: source,
                agent: source_agent.clone(),
                event: first["id"].as_u64().unwrap(),
                replacement: None,
                revert_files: false,
            };
            h.server.command(0, command).unwrap();
            // Nothing is pumped, so the provider's reply has not arrived.
            let copy = h.server.focused.unwrap();
            if oversize {
                let generation = agent(&h, copy).generation;
                h.server.agent_line(copy, generation, Line::Oversize);
            } else {
                let now = Instant::now();
                h.server.forks_due(now);
                h.server.forks_due(now + Duration::from_secs(3600));
            }
            assert!(h.events(copy).iter().any(|e| e["level"] == "error"));
            assert!(agent(&h, copy).session_id.is_none());
            assert!(agent(&h, copy).codex_fork.is_some());
        }
    }

    #[test]
    fn a_codex_pane_writes_a_brief_too() {
        let mut h = harness("continue-codex", false);
        let pane = h.new_codex(None);
        h.pump("codex ready", |s| {
            s.panes[&pane]
                .agent
                .as_deref()
                .unwrap()
                .session_id
                .is_some()
        });
        brief(&mut h, 0, pane).unwrap();
        let text = ready(&mut h, pane);
        assert!(text.starts_with("Continue: fake codex task"), "{text}");
        let events = h.events(pane);
        let completed = events.iter().find(|e| e["kind"] == "turn_end").unwrap();
        assert!(completed.get("codex_turn").is_none());
        let new = new_agent(
            &mut h,
            0,
            NewAgent {
                prompt: Some("go on in codex"),
                from: Some(pane),
                ..fake("fake-codex")
            },
        );
        // The fake codex preset is a codex agent: name the provider.
        assert!(new.is_err(), "fake-codex needs provider codex");
        h.server
            .command(
                0,
                Command::NewAgent {
                    provider: Some("codex".into()),
                    preset: Some("fake-codex".into()),
                    cwd: Some(h.dir.clone()),
                    cwd_from: None,
                    model: None,
                    effort: None,
                    prompt: Some("go on in codex".into()),
                    area: Area {
                        width: 120,
                        height: 40,
                    },
                    permission_mode: None,
                    confirm_bypass: false,
                    continue_from: Some(pane),
                    chat: None,
                },
            )
            .unwrap();
        assert!(agent(&h, pane).links.settled);
    }
}
