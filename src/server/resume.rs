//! Parking at a usage limit and resuming after it resets (#31).
//!
//! A provider that stops at a usage limit leaves the pane parked
//! (`AgentMeta.limit`). When the provider said when the limit resets, perch
//! resumes the same session that much later plus a margin, with a short
//! neutral prompt; otherwise the pane offers "Resume now". Only the provider
//! the pane currently runs is ever resumed: a handoff (#55) clears the limit,
//! and parked legs have no timer. The parked state is stored, so a restarted
//! daemon resumes on time too.

use serde_json::json;

use super::agent::AutoResumed;
use super::cron;
use super::state::Server;
use crate::layout::PaneId;
use crate::proto::RingKind;

/// What a resumed session is told.
pub const RESUME_PROMPT: &str = "The usage limit has reset. Continue where you left off.";

/// A reset further away than this is taken as unknown (no auto resume).
const MAX_WAIT_SECS: u64 = 31 * 24 * 3600;

/// The margin after the reset, at least and at most.
const MIN_MARGIN_SECS: u64 = 30;
const MAX_MARGIN_SECS: u64 = 3600;

/// A limit this soon after an automatic resume counts as hitting it again
/// right away.
const RIGHT_AWAY_SECS: u64 = 300;

/// Automatic resumes in one parking episode that may hit the limit again
/// right away; after that only "Resume now" resumes.
const MAX_QUICK_LIMITS: u32 = 2;

impl Server {
    /// Wall-clock time in ms; tests set `clock`.
    pub(super) fn wall_ms(&self) -> u64 {
        self.clock.unwrap_or_else(super::agent_panes::now_ms)
    }

    fn save_limit(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        let id = agent.id.clone();
        let limit = agent
            .limit
            .as_ref()
            .and_then(|l| serde_json::to_string(l).ok());
        if let Some(store) = self.store.as_mut() {
            store.set_limit(&id, limit.as_deref());
        }
    }

    /// The pane's provider stopped at a usage limit and nothing handed it
    /// over: park it, with a resume time when the reset is known.
    pub(super) fn park(&mut self, pane: PaneId) {
        let now = self.wall_ms() / 1000;
        let auto = self.cfg.agents.auto_resume;
        let margin = self
            .cfg
            .agents
            .resume_margin_secs
            .clamp(MIN_MARGIN_SECS, MAX_MARGIN_SECS);
        let zone = self.zone;
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        let resumable = agent.session_id.is_some();
        let unattended = unattended_mode(&agent.spec);
        // The parking episode so far: an automatic resume that ran into the
        // limit again right away counts against `MAX_QUICK_LIMITS`.
        let previous = agent.auto_resumed.map(|r| AutoResumed {
            count: if now <= r.at.saturating_add(RIGHT_AWAY_SECS) {
                r.count + 1
            } else {
                0
            },
            ..r
        });
        agent.auto_resumed = previous;
        let Some(limit) = agent.limit.as_mut() else {
            return;
        };
        let resets = limit
            .resets_at
            .filter(|&at| at <= now.saturating_add(MAX_WAIT_SECS));
        let stopped = match (unattended, previous) {
            // Nobody watches an automatic resume: never in Auto or Bypass (#62).
            (Some(mode), _) => Some(format!(
                "it runs in {mode}, which perch never resumes unattended"
            )),
            (_, Some(r)) if r.count >= MAX_QUICK_LIMITS => Some(format!(
                "{} automatic resumes in a row hit the limit again right away",
                r.count
            )),
            // The provider still names a reset perch already waited for.
            (_, Some(r)) if resets.is_some_and(|at| at <= r.resume_at) => {
                Some("the provider still reports a reset time that has passed".to_string())
            }
            _ => None,
        };
        limit.resume_at = match resets {
            Some(at) if auto && resumable && stopped.is_none() => Some(at.max(now) + margin),
            _ => None,
        };
        let level = if stopped.is_some() { "warn" } else { "info" };
        let text = match (limit.resume_at, resets, stopped) {
            (_, _, Some(why)) => format!(
                "Parked at the usage limit; perch stopped resuming by itself ({why}). Resume now continues this session."
            ),
            (Some(at), _, None) => format!(
                "Parked at the usage limit; perch resumes this session at {}.",
                cron::format(zone, at as i64)
            ),
            (None, Some(at), None) => format!(
                "Parked at the usage limit, which resets at {}. Resume now continues this session.",
                cron::format(zone, at as i64)
            ),
            (None, None, None) => {
                "Parked at the usage limit. Resume now continues this session once it has reset."
                    .into()
            }
        };
        self.save_limit(pane);
        self.agent_emit(
            pane,
            vec![json!({"kind": "notice", "level": level, "text": text})],
        );
        self.publish_state();
    }

    /// Resume a parked agent: its session goes on with `RESUME_PROMPT`.
    /// `auto`: the reset time passed (not a user's click).
    pub(super) fn agent_resume(&mut self, pane: PaneId, auto: bool) -> Result<(), String> {
        let agent = self.agent_mut(pane)?;
        let limit = agent
            .limit
            .clone()
            .ok_or("this agent is not parked at a usage limit")?;
        if limit.provider != agent.spec.provider {
            return Err("the parked provider is no longer this pane's".into());
        }
        if agent.busy {
            return Err("the agent is busy".into());
        }
        if !agent.pending.is_empty() {
            return Err("the agent has open requests".into());
        }
        if auto && let Some(mode) = unattended_mode(&agent.spec) {
            return Err(format!(
                "perch never resumes an agent in {mode} by itself: Resume now continues it"
            ));
        }
        let text = if auto {
            "The usage limit has reset; perch resumes this session."
        } else {
            "Resuming this session."
        };
        self.agent_emit(
            pane,
            vec![json!({"kind": "notice", "level": "info", "text": text})],
        );
        match self.agent_prompt(pane, RESUME_PROMPT) {
            Ok(()) => {
                self.save_limit(pane);
                self.run_resumed(pane);
                Ok(())
            }
            Err(error) => {
                // Stay parked, but never retry by itself in a loop.
                if let Some(limit) = self.agent_mut(pane)?.limit.as_mut() {
                    limit.resume_at = None;
                }
                self.save_limit(pane);
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.set_ring(RingKind::Attention, format!("could not resume: {error}"));
                }
                self.publish_state();
                self.fire(pane);
                Err(error)
            }
        }
    }

    /// Resume every parked agent whose time has come.
    pub(super) fn resume_due(&mut self) {
        let now = self.wall_ms() / 1000;
        let due: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| {
                p.agent.as_deref().is_some_and(|a| {
                    a.limit.as_ref().is_some_and(|l| {
                        l.provider == a.spec.provider && l.resume_at.is_some_and(|at| at <= now)
                    })
                })
            })
            .map(|(&id, _)| id)
            .collect();
        for pane in due {
            // One attempt: a failure leaves it parked for "Resume now".
            let mut resumed = None;
            if let Ok(agent) = self.agent_mut(pane)
                && let Some(limit) = agent.limit.as_mut()
            {
                let count = agent.auto_resumed.map_or(0, |r| r.count);
                resumed = limit.resume_at.take().map(|resume_at| AutoResumed {
                    count,
                    at: now,
                    resume_at,
                });
            }
            let result = self.agent_resume(pane, true);
            // The prompt ended the episode; remember this resume so a limit
            // right after it counts (`park`).
            if let Ok(agent) = self.agent_mut(pane) {
                agent.auto_resumed = resumed;
            }
            if let Err(error) = result {
                self.save_limit(pane);
                self.publish_state();
                self.agent_emit(
                    pane,
                    vec![json!({
                        "kind": "notice",
                        "level": "error",
                        "text": format!("could not resume after the usage limit: {error}"),
                    })],
                );
            }
        }
    }
}

/// The label of the Auto or Bypass mode `spec` runs in: perch never resumes
/// an agent in one by itself (#62).
fn unattended_mode(spec: &super::agent::AgentSpec) -> Option<String> {
    (spec.provider != "codex"
        && super::agent::ELEVATED_MODES.contains(&spec.permission_mode.as_str()))
    .then(|| super::agent::mode_label(&spec.provider, &spec.permission_mode))
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::super::agent_panes::tests::Harness;
    use super::*;
    use crate::proto::Command;

    /// Reset time used by the tests (Unix seconds).
    const RESETS: u64 = 1_800_000_000;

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
        h.server.zone = cron::utc;
        h.server.clock = Some((RESETS - 3600) * 1000);
        h
    }

    fn limit(h: &Harness, pane: PaneId) -> Option<crate::proto::AgentLimit> {
        h.server.panes[&pane]
            .agent
            .as_deref()
            .unwrap()
            .limit
            .clone()
    }

    fn hit_limit(h: &mut Harness, pane: PaneId, prompt: &str) {
        h.server.agent_prompt(pane, prompt).unwrap();
        h.pump("usage limit", |s| {
            s.panes[&pane].agent.as_deref().unwrap().limit.is_some()
        });
    }

    fn log(h: &Harness, key: &str) -> Vec<Value> {
        std::fs::read_to_string(h.dir.join("fake.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter_map(|v| v.get(key).cloned())
            .collect()
    }

    fn resumed(h: &mut Harness, pane: PaneId) {
        h.pump("resumed turn", |s| {
            s.panes[&pane]
                .agent
                .as_deref()
                .unwrap()
                .in_memory(0, 10_000)
                .unwrap()
                .iter()
                .any(|(_, j)| j.contains("echo: The usage limit has reset"))
        });
    }

    #[test]
    fn a_parked_claude_session_resumes_after_the_reset() {
        let mut h = harness("resume-claude", false);
        let pane = h.new_agent();
        hit_limit(&mut h, pane, &format!("limit {RESETS}"));
        let parked = limit(&h, pane).unwrap();
        assert_eq!(parked.resets_at, Some(RESETS));
        assert_eq!(parked.resume_at, Some(RESETS + 60));
        let notice = h
            .events(pane)
            .into_iter()
            .rev()
            .find(|e| e["kind"] == "notice")
            .unwrap();
        assert!(
            notice["text"]
                .as_str()
                .unwrap()
                .contains("resumes this session at 2027-01-15 08:01"),
            "{notice}"
        );
        // Before the reset plus the margin nothing happens.
        h.server.clock = Some((RESETS + 59) * 1000);
        h.server.tick();
        assert!(limit(&h, pane).is_some());
        assert!(!log(&h, "prompt").iter().any(|p| p == RESUME_PROMPT));
        // Then the same session (same process) gets the continuation prompt,
        // shown in the pane.
        h.server.clock = Some((RESETS + 60) * 1000);
        h.server.tick();
        assert!(limit(&h, pane).is_none());
        let user = h
            .events(pane)
            .into_iter()
            .rev()
            .find(|e| e["kind"] == "user")
            .unwrap();
        assert_eq!(user["text"], RESUME_PROMPT);
        resumed(&mut h, pane);
        assert_eq!(log(&h, "argv").len(), 1, "one process, same session");
        assert_eq!(log(&h, "prompt").last().unwrap(), RESUME_PROMPT);
        // Once only.
        h.server.tick();
        assert_eq!(
            log(&h, "prompt")
                .iter()
                .filter(|p| *p == RESUME_PROMPT)
                .count(),
            1
        );
    }

    #[test]
    fn the_parked_state_survives_a_restart_and_resumes_with_the_session() {
        let mut h = harness("resume-restart", true);
        let pane = h.new_agent();
        hit_limit(&mut h, pane, &format!("limit {RESETS}"));
        let session = h.server.panes[&pane]
            .agent
            .as_deref()
            .unwrap()
            .session_id
            .clone()
            .unwrap();
        let mut h = h.restart();
        h.server.zone = cron::utc;
        let pane = *h.server.panes.keys().next().unwrap();
        let parked = limit(&h, pane).unwrap();
        assert_eq!(parked.resume_at, Some(RESETS + 60));
        assert!(h.server.panes[&pane].ring.is_some());
        assert!(h.server.panes[&pane].meta().agent.unwrap().limit.is_some());
        h.server.clock = Some((RESETS + 30) * 1000);
        h.server.tick();
        assert!(limit(&h, pane).is_some());
        h.server.clock = Some((RESETS + 61) * 1000);
        h.server.tick();
        resumed(&mut h, pane);
        let argv = log(&h, "argv");
        assert!(
            argv.last()
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a.as_str() == Some(&format!("--resume={session}"))),
            "{argv:?}"
        );
        // Resumed means no longer parked, after another restart too.
        let h = h.restart();
        let pane = *h.server.panes.keys().next().unwrap();
        assert!(limit(&h, pane).is_none());
    }

    #[test]
    fn without_a_reset_time_only_resume_now_and_only_from_outside_panes() {
        let mut h = harness("resume-codex", false);
        let pane = h.new_codex(None);
        hit_limit(&mut h, pane, "limit");
        let parked = limit(&h, pane).unwrap();
        assert_eq!(parked.provider, "codex");
        assert_eq!(parked.resets_at, None);
        assert_eq!(parked.resume_at, None);
        h.server.clock = Some(u64::MAX / 2);
        h.server.tick();
        assert!(limit(&h, pane).is_some(), "no auto resume without a reset");
        // A process inside a pane can't resume it; the user can.
        h.attach_as(7, true);
        let refused = h
            .server
            .command(7, Command::AgentResume { pane })
            .unwrap_err();
        assert!(refused.contains("inside a perch pane"), "{refused}");
        h.server.command(0, Command::AgentResume { pane }).unwrap();
        assert!(limit(&h, pane).is_none());
        let err = h
            .server
            .command(0, Command::AgentResume { pane })
            .unwrap_err();
        assert!(err.contains("not parked"), "{err}");
    }

    fn resumes(h: &Harness) -> usize {
        log(h, "prompt")
            .iter()
            .filter(|p| *p == RESUME_PROMPT)
            .count()
    }

    fn last_notice(h: &Harness, pane: PaneId) -> Value {
        h.events(pane)
            .into_iter()
            .rev()
            .find(|e| e["kind"] == "notice")
            .unwrap()
    }

    /// Tick at `secs` and wait until the agent is parked again.
    fn refused_again(h: &mut Harness, pane: PaneId, secs: u64) {
        let before = resumes(h);
        h.server.clock = Some(secs * 1000);
        h.server.tick();
        h.pump("refused again", |s| {
            let a = s.panes[&pane].agent.as_deref().unwrap();
            a.limit.is_some() && !a.busy
        });
        assert_eq!(resumes(h), before + 1);
    }

    #[test]
    fn a_stale_reset_time_stops_auto_resume_after_one_attempt() {
        let mut h = harness("resume-stale", false);
        let pane = h.new_agent();
        hit_limit(&mut h, pane, &format!("stuck {RESETS}"));
        assert_eq!(limit(&h, pane).unwrap().resume_at, Some(RESETS + 60));
        // The provider refuses again and still names the same reset.
        refused_again(&mut h, pane, RESETS + 60);
        let parked = limit(&h, pane).unwrap();
        assert_eq!(parked.resume_at, None, "no loop on a stale resetsAt");
        let notice = last_notice(&h, pane);
        assert_eq!(notice["level"], "warn");
        assert!(
            notice["text"]
                .as_str()
                .unwrap()
                .contains("stopped resuming by itself"),
            "{notice}"
        );
        for secs in [RESETS + 61, RESETS + 600, RESETS + 7200] {
            h.server.clock = Some(secs * 1000);
            h.server.tick();
        }
        assert_eq!(resumes(&h), 1);
        // Resume now still works.
        h.server.command(0, Command::AgentResume { pane }).unwrap();
        h.pump("resumed by hand", |s| {
            s.panes[&pane].agent.as_deref().unwrap().limit.is_some()
        });
        assert_eq!(resumes(&h), 2);
    }

    #[test]
    fn two_resumes_that_hit_the_limit_right_away_end_auto_resume() {
        let mut h = harness("resume-twice", false);
        let pane = h.new_agent();
        // Each refusal names a reset two minutes later than the last.
        hit_limit(&mut h, pane, &format!("stuck {RESETS} 120"));
        refused_again(&mut h, pane, RESETS + 60);
        assert_eq!(limit(&h, pane).unwrap().resume_at, Some(RESETS + 180));
        refused_again(&mut h, pane, RESETS + 180);
        assert_eq!(limit(&h, pane).unwrap().resume_at, None);
        let text = last_notice(&h, pane)["text"].as_str().unwrap().to_string();
        assert!(text.contains("2 automatic resumes in a row"), "{text}");
        h.server.clock = Some((RESETS + 3600) * 1000);
        h.server.tick();
        assert_eq!(resumes(&h), 2);
    }

    #[test]
    fn the_resume_margin_is_clamped() {
        for (margin, expect) in [(0, 30), (5, 30), (90, 90), (1_000_000, 3600)] {
            let mut h = harness(&format!("resume-margin-{margin}"), false);
            h.server.cfg.agents.resume_margin_secs = margin;
            let pane = h.new_agent();
            hit_limit(&mut h, pane, &format!("limit {RESETS}"));
            assert_eq!(limit(&h, pane).unwrap().resume_at, Some(RESETS + expect));
        }
    }

    #[test]
    fn auto_resume_can_be_turned_off() {
        let mut h = harness("resume-off", false);
        h.server.cfg.agents.auto_resume = false;
        let pane = h.new_agent();
        hit_limit(&mut h, pane, &format!("limit {RESETS}"));
        assert_eq!(limit(&h, pane).unwrap().resume_at, None);
        h.server.clock = Some((RESETS + 3600) * 1000);
        h.server.tick();
        assert!(limit(&h, pane).is_some());
    }

    #[test]
    fn a_handed_over_pane_never_resumes_the_leg_it_left() {
        let mut h = harness("resume-handoff", false);
        h.server.cfg.agents.fallback = vec!["codex".into()];
        let pane = h.new_agent();
        h.server
            .agent_prompt(pane, &format!("limit {RESETS}"))
            .unwrap();
        h.pump("auto handoff", |s| {
            s.panes[&pane].agent.as_deref().unwrap().spec.provider == "codex"
        });
        assert!(limit(&h, pane).is_none());
        h.server.clock = Some((RESETS + 3600) * 1000);
        h.server.tick();
        assert!(!log(&h, "prompt").iter().any(|p| p == RESUME_PROMPT));
    }
}
