//! Scheduled agents and their run history (#26).
//!
//! A schedule starts an agent pane (an agent preset, a prompt, a folder) on a
//! five-field cron expression in local time. Each start, skip or failure is a
//! run record with its status and the agent's last message. Schedules and
//! runs live in the agent store, so they survive a restart; a run missed
//! while the daemon was down starts once when it comes back within the grace
//! window, never one per missed slot.
//!
//! Scheduled agents go through the same path as any agent pane: the preset is
//! checked like a new agent's, the folder must exist, trust and sandbox rules
//! apply, and permission requests wait in the inbox. Nothing auto-approves.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ClientId;
use super::agent;
use super::cron::Cron;
use super::state::Server;
use crate::layout::{PaneId, inner};
use crate::proto::{RunMeta, RunStatus, ScheduleMeta, ScheduleSpec, ServerMsg};

/// Schedules at most.
const MAX_SCHEDULES: usize = 100;
/// Runs kept per schedule (in the store and in memory).
pub const KEEP_RUNS: usize = 50;
/// Runs per schedule sent to clients.
const SENT_RUNS: usize = 20;
/// The longest grace window for missed runs.
const MAX_GRACE_SECS: u64 = 24 * 3600;
const MAX_NAME: usize = 80;
const MAX_SUMMARY: usize = 600;
/// Prompt characters sent to watchers (view devices included); the whole
/// prompt takes a full-scope `schedule_get`.
const SENT_PROMPT: usize = 200;

/// A schedule as the daemon keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    #[serde(flatten)]
    pub spec: ScheduleSpec,
    /// Every slot up to here (Unix seconds) was handled: run, skipped or
    /// missed. Set to now on create, on a cron change and when enabled.
    pub checked: i64,
    /// The first slot after `.0` (the `checked` it was computed for), so the
    /// once-a-second check doesn't search the calendar again each time.
    /// Cleared when the cron or `enabled` changes.
    #[serde(skip)]
    due: Option<(i64, Option<i64>)>,
}

/// How far ahead of the clock `checked` may be before perch takes it that the
/// clock went back.
const CLOCK_SLACK_SECS: i64 = 120;

/// Schedules, runs and who watches them.
#[derive(Default)]
pub struct Schedules {
    pub list: Vec<Schedule>,
    /// Oldest first.
    pub runs: Vec<RunMeta>,
    pub watchers: HashSet<ClientId>,
    /// The wall-clock second last checked.
    last_check: i64,
    /// The next schedule id: ids are never reused, so a client holding an
    /// old id can't act on a newer schedule (kept in the store's `meta`).
    next_id: u64,
}

fn id_of(spec: &ScheduleSpec) -> u64 {
    spec.id.unwrap_or_default()
}

impl Server {
    /// Load schedules and runs from the store. Runs that were going when the
    /// daemon stopped ended with it.
    pub(super) fn load_schedules(&mut self) {
        let Some(store) = self.store.as_mut() else {
            return;
        };
        let list: Vec<Schedule> = store
            .schedules()
            .iter()
            .filter_map(|body| serde_json::from_str(body).ok())
            .collect();
        let mut runs: Vec<RunMeta> = store
            .runs()
            .iter()
            .filter_map(|body| serde_json::from_str(body).ok())
            .collect();
        self.schedules.next_id = store.next_schedule_id().unwrap_or(1);
        let now = self.wall_ms();
        let mut ended = Vec::new();
        for run in runs.iter_mut().filter(|r| r.status.active()) {
            run.status = RunStatus::Failed;
            run.ended_ms = Some(now);
            run.reason = Some("perch restarted during the run".into());
            ended.push(run.clone());
        }
        self.schedules.list = list;
        self.schedules.runs = runs;
        for run in ended {
            self.save_run(&run);
        }
    }

    fn save_schedule(&mut self, schedule: &Schedule) {
        if let (Some(store), Ok(body)) = (self.store.as_mut(), serde_json::to_string(schedule)) {
            store.save_schedule(id_of(&schedule.spec), &body);
        }
    }

    fn save_run(&mut self, run: &RunMeta) {
        let mut stored = run.clone();
        stored.pane = None;
        if let (Some(store), Ok(body)) = (self.store.as_mut(), serde_json::to_string(&stored)) {
            store.save_run(run.id, run.schedule, &body, KEEP_RUNS);
        }
    }

    /// Add or update a run in memory and the store, keeping `KEEP_RUNS`.
    fn put_run(&mut self, run: RunMeta) {
        self.save_run(&run);
        let runs = &mut self.schedules.runs;
        match runs.iter_mut().find(|r| r.id == run.id) {
            Some(slot) => *slot = run,
            None => {
                let schedule = run.schedule;
                runs.push(run);
                let count = runs.iter().filter(|r| r.schedule == schedule).count();
                if count > KEEP_RUNS {
                    let mut extra = count - KEEP_RUNS;
                    runs.retain(|r| {
                        let drop = extra > 0 && r.schedule == schedule;
                        if drop {
                            extra -= 1;
                        }
                        !drop
                    });
                }
            }
        }
        self.publish_schedules();
    }

    /// The pane running agent `id`, if it is open.
    pub(super) fn pane_of(&self, agent: &str) -> Option<PaneId> {
        self.panes
            .iter()
            .find(|(_, p)| p.agent.as_deref().is_some_and(|a| a.id == agent))
            .map(|(&id, _)| id)
    }

    pub(super) fn schedule_metas(&self) -> Vec<ScheduleMeta> {
        let now = (self.wall_ms() / 1000) as i64;
        self.schedules
            .list
            .iter()
            .map(|s| {
                let id = id_of(&s.spec);
                let next_run = match s.due {
                    // Cached and still ahead: the same as searching from now.
                    Some((key, Some(next))) if key == s.checked && next > now => Some(next),
                    _ => Cron::parse(&s.spec.cron)
                        .ok()
                        .and_then(|c| c.next_after(s.checked.max(now), self.zone)),
                }
                .filter(|_| s.spec.enabled)
                .map(|t| t as u64 * 1000);
                let runs = self
                    .schedules
                    .runs
                    .iter()
                    .rev()
                    .filter(|r| r.schedule == id)
                    .take(SENT_RUNS)
                    .map(|r| {
                        let mut r = r.clone();
                        r.pane = r.agent.as_deref().and_then(|a| self.pane_of(a));
                        r
                    })
                    .collect();
                ScheduleMeta {
                    spec: s.spec.clone(),
                    next_run,
                    prompt_clipped: false,
                    runs,
                }
            })
            .collect()
    }

    /// What watchers get: prompts cut to `SENT_PROMPT` characters, so every
    /// watching client doesn't receive each full prompt on every change.
    fn watched_metas(&self) -> Vec<ScheduleMeta> {
        let mut metas = self.schedule_metas();
        for meta in &mut metas {
            if let Some((cut, _)) = meta.spec.prompt.char_indices().nth(SENT_PROMPT) {
                meta.spec.prompt.truncate(cut);
                meta.prompt_clipped = true;
            }
        }
        metas
    }

    pub(super) fn publish_schedules(&mut self) {
        if self.schedules.watchers.is_empty() {
            return;
        }
        let schedules = self.watched_metas();
        let watchers: Vec<ClientId> = self.schedules.watchers.iter().copied().collect();
        for client in watchers {
            if self.clients.contains_key(&client) {
                let schedules = schedules.clone();
                self.send_to(client, ServerMsg::Schedules { schedules });
            } else {
                self.schedules.watchers.remove(&client);
            }
        }
    }

    pub fn schedule_subscribe(&mut self, client: ClientId) {
        self.schedules.watchers.insert(client);
        let message = ServerMsg::Schedules {
            schedules: self.watched_metas(),
        };
        self.send_to(client, message);
    }

    /// The agent preset `name`, or why it can't run.
    pub(super) fn schedule_preset(&self, name: &str) -> Result<String, String> {
        let preset = self
            .cfg
            .preset(name)
            .ok_or_else(|| format!("no preset named '{name}'"))?;
        // Nobody watches a scheduled run: never Auto or Bypass (#62).
        if let Some(mode @ ("auto" | "bypassPermissions")) = preset.permission_mode.as_deref() {
            return Err(format!(
                "preset '{name}' runs in {mode}: schedules never run in auto or bypassPermissions"
            ));
        }
        preset
            .agent
            .clone()
            .filter(|p| agent::PROVIDERS.contains(&p.as_str()))
            .ok_or_else(|| format!("preset '{name}' is not an agent preset"))
    }

    pub(super) fn check_folder(cwd: &Path) -> Result<(), String> {
        if !cwd.is_absolute() {
            return Err(format!("{} is not an absolute path", cwd.display()));
        }
        if !cwd.is_dir() {
            return Err(format!("{} is not a folder", cwd.display()));
        }
        Ok(())
    }

    /// Create or edit a schedule. The caller checked the scope and that the
    /// client runs outside every pane.
    pub fn schedule_save(&mut self, mut spec: ScheduleSpec) -> Result<ScheduleMeta, String> {
        spec.name = spec.name.trim().to_string();
        if spec.name.is_empty() || spec.name.chars().count() > MAX_NAME {
            return Err(format!(
                "a schedule needs a name of 1 to {MAX_NAME} characters"
            ));
        }
        if spec.name.chars().any(char::is_control) {
            return Err("the name has control characters".into());
        }
        spec.cron = spec.cron.trim().to_string();
        let cron = Cron::parse(&spec.cron)?;
        let now = (self.wall_ms() / 1000) as i64;
        if cron.next_after(now, self.zone).is_none() {
            return Err(format!("'{}' never runs", spec.cron));
        }
        self.schedule_preset(&spec.preset)?;
        if spec.prompt.trim().is_empty() {
            return Err("a schedule needs a prompt".into());
        }
        if spec.prompt.len() > agent::MAX_PROMPT {
            return Err(format!("prompt longer than {} bytes", agent::MAX_PROMPT));
        }
        Self::check_folder(&spec.cwd)?;
        // Stored resolved: a link in the path swapped later can't move the
        // run elsewhere (`launch` checks it again).
        spec.cwd =
            std::fs::canonicalize(&spec.cwd).map_err(|e| format!("{}: {e}", spec.cwd.display()))?;
        let schedule = match spec.id {
            Some(id) => {
                let old = self
                    .schedules
                    .list
                    .iter_mut()
                    .find(|s| s.spec.id == Some(id))
                    .ok_or_else(|| format!("no schedule {id}"))?;
                Self::check_rev(&old.spec, Some(spec.rev))?;
                spec.rev = old.spec.rev + 1;
                // A new time or a schedule switched on starts from now: no
                // runs for slots from before the change.
                if old.spec.cron != spec.cron || (spec.enabled && !old.spec.enabled) {
                    old.checked = now;
                }
                old.spec = spec;
                old.due = None;
                old.clone()
            }
            None => {
                if self.schedules.list.len() >= MAX_SCHEDULES {
                    return Err(format!("at most {MAX_SCHEDULES} schedules"));
                }
                let id = self.new_schedule_id();
                spec.id = Some(id);
                spec.rev = 1;
                let schedule = Schedule {
                    spec,
                    checked: now,
                    due: None,
                };
                self.schedules.list.push(schedule.clone());
                schedule
            }
        };
        self.save_schedule(&schedule);
        self.publish_schedules();
        let id = schedule.spec.id;
        Ok(self
            .schedule_metas()
            .into_iter()
            .find(|m| m.spec.id == id)
            .unwrap())
    }

    /// A fresh schedule id, above every id handed out before.
    fn new_schedule_id(&mut self) -> u64 {
        let floor = self
            .schedules
            .list
            .iter()
            .map(|s| id_of(&s.spec))
            .chain(self.schedules.runs.iter().map(|r| r.schedule))
            .max()
            .unwrap_or(0)
            + 1;
        let id = self.schedules.next_id.max(floor);
        self.schedules.next_id = id + 1;
        if let Some(store) = self.store.as_mut() {
            store.set_next_schedule_id(id + 1);
        }
        id
    }

    /// Refuse a change made from an older copy of the schedule.
    fn check_rev(spec: &ScheduleSpec, rev: Option<u64>) -> Result<(), String> {
        match rev {
            Some(rev) if rev != spec.rev => Err(format!(
                "schedule {} changed since it was loaded (revision {rev}, now {}); reload and try again",
                id_of(spec),
                spec.rev
            )),
            _ => Ok(()),
        }
    }

    fn schedule_spec(&self, id: u64) -> Result<&ScheduleSpec, String> {
        self.schedules
            .list
            .iter()
            .find(|s| s.spec.id == Some(id))
            .map(|s| &s.spec)
            .ok_or_else(|| format!("no schedule {id}"))
    }

    /// Switch a schedule on or off, nothing else (the web toggle).
    pub fn schedule_enable(
        &mut self,
        id: u64,
        enabled: bool,
        rev: u64,
    ) -> Result<ScheduleMeta, String> {
        Self::check_rev(self.schedule_spec(id)?, Some(rev))?;
        let now = (self.wall_ms() / 1000) as i64;
        let schedule = self
            .schedules
            .list
            .iter_mut()
            .find(|s| s.spec.id == Some(id))
            .unwrap();
        if enabled && !schedule.spec.enabled {
            schedule.checked = now;
        }
        if schedule.spec.enabled != enabled {
            schedule.spec.enabled = enabled;
            schedule.spec.rev += 1;
            schedule.due = None;
        }
        let schedule = schedule.clone();
        self.save_schedule(&schedule);
        self.publish_schedules();
        Ok(self
            .schedule_metas()
            .into_iter()
            .find(|m| m.spec.id == Some(id))
            .unwrap())
    }

    /// Delete a schedule and its history. A run still going keeps its pane.
    pub fn schedule_delete(&mut self, id: u64, rev: Option<u64>) -> Result<(), String> {
        Self::check_rev(self.schedule_spec(id)?, rev)?;
        self.schedules.list.retain(|s| s.spec.id != Some(id));
        self.schedules.runs.retain(|r| r.schedule != id);
        if let Some(store) = self.store.as_mut() {
            store.delete_schedule(id);
        }
        self.publish_schedules();
        Ok(())
    }

    /// Start schedule `id` now, under the same rules as a timed run.
    pub fn schedule_run_now(&mut self, id: u64, rev: Option<u64>) -> Result<RunMeta, String> {
        Self::check_rev(self.schedule_spec(id)?, rev)?;
        let now = self.wall_ms();
        Ok(self.start_run(id, now, true))
    }

    fn new_run(&self, schedule: u64, scheduled_ms: u64, manual: bool) -> RunMeta {
        let now = self.wall_ms();
        RunMeta {
            id: self.schedules.runs.iter().map(|r| r.id).max().unwrap_or(0) + 1,
            schedule,
            scheduled_ms,
            started_ms: now,
            ended_ms: None,
            status: RunStatus::Running,
            manual,
            reason: None,
            agent: None,
            pane: None,
            summary: None,
        }
    }

    /// Start a run of schedule `id` for the slot at `scheduled_ms`, or record
    /// why it didn't start.
    fn start_run(&mut self, id: u64, scheduled_ms: u64, manual: bool) -> RunMeta {
        let mut run = self.new_run(id, scheduled_ms, manual);
        let now = run.started_ms;
        let going = self
            .schedules
            .runs
            .iter()
            .filter(|r| r.status.holds_slot())
            .count();
        let max = self.cfg.schedules.max_concurrent;
        let previous = self
            .schedules
            .runs
            .iter()
            .rev()
            .find(|r| r.schedule == id && r.status.holds_slot())
            .map(|r| r.status);
        let skip = if previous == Some(RunStatus::Limit) {
            Some("the previous run is parked at a usage limit".to_string())
        } else if previous.is_some() {
            Some("the previous run is still going".to_string())
        } else if going >= max {
            Some(format!("{going} scheduled runs are going (at most {max})"))
        } else {
            None
        };
        if let Some(reason) = skip {
            run.status = RunStatus::Skipped;
            run.ended_ms = Some(now);
            run.reason = Some(reason);
        } else {
            match self.launch(id) {
                Ok((pane, agent)) => {
                    run.agent = Some(agent);
                    run.pane = Some(pane);
                }
                Err(error) => {
                    run.status = RunStatus::Failed;
                    run.ended_ms = Some(now);
                    run.reason = Some(agent::clip(&error, 300));
                }
            }
        }
        self.put_run(run.clone());
        run
    }

    /// Open the agent pane of a run, in a workspace named after the schedule.
    fn launch(&mut self, id: u64) -> Result<(PaneId, String), String> {
        let spec = self
            .schedules
            .list
            .iter()
            .find(|s| s.spec.id == Some(id))
            .map(|s| s.spec.clone())
            .ok_or_else(|| format!("no schedule {id}"))?;
        let provider = self.schedule_preset(&spec.preset)?;
        // Checked again: the folder may be gone since the schedule was saved,
        // or a link in its path may now point somewhere else.
        Self::check_folder(&spec.cwd)?;
        let real =
            std::fs::canonicalize(&spec.cwd).map_err(|e| format!("{}: {e}", spec.cwd.display()))?;
        if real != spec.cwd {
            return Err(format!(
                "{} now resolves to {} (a link in its path changed since the schedule was saved); save the schedule again to run there",
                spec.cwd.display(),
                real.display()
            ));
        }
        self.close_finished_run(id);
        let (name, agent) = self.resolve_agent(
            Some(provider),
            Some(spec.preset.clone()),
            Some(spec.cwd.clone()),
            None,
        )?;
        let area = self.nominal(0);
        let r = inner(area);
        let pane = self.spawn_structured(
            &name,
            agent,
            r.height.max(10),
            r.width.max(20),
            None,
            Some(&spec.prompt),
        )?;
        let wi = self.add_workspace(pane, Some(spec.name.clone()), area);
        self.spawned(pane, wi, false, false);
        let agent = self.panes[&pane].agent.as_deref().unwrap().id.clone();
        Ok((pane, agent))
    }

    /// One finished run's pane per schedule stays open: the one before the
    /// new run closes when it is done or failed and idle. Its history stays
    /// in the store and its summary in the run.
    fn close_finished_run(&mut self, id: u64) {
        let Some(previous) = self
            .schedules
            .runs
            .iter()
            .rev()
            .find(|r| r.schedule == id && r.agent.is_some())
        else {
            return;
        };
        if !matches!(previous.status, RunStatus::Done | RunStatus::Failed) {
            return;
        }
        let Some(pane) = previous.agent.as_deref().and_then(|a| self.pane_of(a)) else {
            return;
        };
        let idle = self.panes[&pane]
            .agent
            .as_deref()
            .is_some_and(|a| !a.busy && a.pending.is_empty() && a.limit.is_none());
        if idle {
            self.close_pane(pane);
        }
    }

    /// Start what is due. Called every tick; does its work once per second.
    pub(super) fn schedules_due(&mut self) {
        let now = (self.wall_ms() / 1000) as i64;
        if now == self.schedules.last_check {
            return;
        }
        self.schedules.last_check = now;
        self.runs_sweep();
        let grace = self.cfg.schedules.missed_grace_secs.min(MAX_GRACE_SECS) as i64;
        let zone = self.zone;
        for i in 0..self.schedules.list.len() {
            let schedule = &mut self.schedules.list[i];
            // The clock went back (after a jump forward): slots up to the
            // old `checked` would wait for it. Start from now instead.
            if schedule.checked > now + CLOCK_SLACK_SECS {
                schedule.checked = now;
                schedule.due = None;
                let schedule = schedule.clone();
                self.save_schedule(&schedule);
                if schedule.spec.enabled {
                    let mut run = self.new_run(id_of(&schedule.spec), now as u64 * 1000, false);
                    run.status = RunStatus::Skipped;
                    run.ended_ms = Some(run.started_ms);
                    run.reason = Some("clock moved back".into());
                    self.put_run(run);
                }
                continue;
            }
            if !schedule.spec.enabled {
                continue;
            }
            let checked = schedule.checked;
            let next = match schedule.due {
                Some((key, next)) if key == checked => next,
                _ => {
                    let next = Cron::parse(&schedule.spec.cron)
                        .ok()
                        .and_then(|c| c.next_after(checked, zone));
                    schedule.due = Some((checked, next));
                    next
                }
            };
            let Some(first) = next.filter(|&t| t <= now) else {
                continue;
            };
            let schedule = &self.schedules.list[i];
            let Ok(cron) = Cron::parse(&schedule.spec.cron) else {
                continue;
            };
            // The newest slot within the grace window: all missed slots
            // collapse into at most one run.
            let mut latest = None;
            let mut t = schedule.checked.max(now - grace - 60);
            while let Some(next) = cron.next_after(t, zone).filter(|&n| n <= now) {
                latest = Some(next);
                t = next;
            }
            let id = id_of(&schedule.spec);
            self.schedules.list[i].checked = now;
            let schedule = self.schedules.list[i].clone();
            self.save_schedule(&schedule);
            match latest {
                Some(slot) if now - slot <= grace => {
                    self.start_run(id, slot as u64 * 1000, false);
                }
                _ => {
                    let mut run = self.new_run(id, first as u64 * 1000, false);
                    run.status = RunStatus::Skipped;
                    run.ended_ms = Some(run.started_ms);
                    run.reason = Some("missed while perch was not running".into());
                    self.put_run(run);
                }
            }
        }
    }

    /// Runs whose pane closed or whose agent stopped without finishing, and
    /// parked runs whose agent went on (a prompt or a handoff ended the
    /// parking without `agent_resume`).
    fn runs_sweep(&mut self) {
        let changed: Vec<(usize, Option<&'static str>)> = self
            .schedules
            .runs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.status.holds_slot())
            .filter_map(|(i, r)| {
                let pane = r.agent.as_deref().and_then(|a| self.pane_of(a));
                match pane.and_then(|p| self.panes[&p].agent.as_deref()) {
                    None => Some((i, Some("the pane was closed"))),
                    // A parked agent's process may be gone: it starts again
                    // with its session when it resumes.
                    Some(a) if r.status == RunStatus::Limit => {
                        a.limit.is_none().then_some((i, None))
                    }
                    Some(a) if !a.running() && !a.busy => Some((i, Some("the agent stopped"))),
                    Some(_) => None,
                }
            })
            .collect();
        let now = self.wall_ms();
        for (i, reason) in changed {
            let mut run = self.schedules.runs[i].clone();
            match reason {
                Some(reason) => {
                    run.status = RunStatus::Failed;
                    run.ended_ms = Some(now);
                    run.reason = Some(reason.into());
                }
                None => {
                    run.status = RunStatus::Running;
                    run.ended_ms = None;
                }
            }
            self.put_run(run);
        }
    }

    /// The agent's newest message, as a run's summary.
    fn summary(&self, pane: PaneId) -> Option<String> {
        let agent = self.panes.get(&pane)?.agent.as_deref()?;
        let after = agent.oldest_in_memory()?.saturating_sub(1);
        agent
            .in_memory(after, agent::MEMORY_EVENTS)?
            .iter()
            .rev()
            .filter_map(|(_, json)| serde_json::from_str::<Value>(json).ok())
            .find(|e| e["kind"] == "text")
            .and_then(|e| {
                e["text"]
                    .as_str()
                    .map(|t| agent::clip(t.trim(), MAX_SUMMARY))
            })
    }

    /// Follow a run's agent: needs you while a request is open, done or
    /// failed when its turn ends, limit when it is parked at a usage limit.
    pub(super) fn run_observe(&mut self, pane: PaneId, events: &[Value]) {
        if !self
            .schedules
            .runs
            .iter()
            .any(|r| r.status.active() || r.status == RunStatus::Limit)
        {
            return;
        }
        let Some(agent) = self.panes.get(&pane).and_then(|p| p.agent.as_deref()) else {
            return;
        };
        let Some(run) = self.schedules.runs.iter().rev().find(|r| {
            r.agent.as_deref() == Some(agent.id.as_str())
                && (r.status.active() || r.status == RunStatus::Limit)
        }) else {
            return;
        };
        let mut run = run.clone();
        let now = self.wall_ms();
        let end = events.iter().rev().find(|e| e["kind"] == "turn_end");
        let status = if events.iter().any(|e| e["kind"] == "limit") {
            // Handed over by the fallback: still going on the other provider.
            if agent.limit.is_some() {
                RunStatus::Limit
            } else {
                RunStatus::Running
            }
        } else if !agent.pending.is_empty() {
            RunStatus::NeedsYou
        } else if let Some(end) = end {
            if end["is_error"] == true {
                run.reason = Some(agent::clip(end["text"].as_str().unwrap_or("").trim(), 300));
                RunStatus::Failed
            } else {
                RunStatus::Done
            }
        } else if run.status == RunStatus::NeedsYou {
            RunStatus::Running
        } else {
            return;
        };
        if status == run.status && end.is_none() {
            return;
        }
        run.status = status;
        run.ended_ms = (!status.active()).then_some(now);
        if !status.active() {
            run.summary = self.summary(pane);
        }
        self.put_run(run);
    }

    /// A parked run's agent resumed after its usage limit (#31).
    pub(super) fn run_resumed(&mut self, pane: PaneId) {
        let Some(agent) = self.panes.get(&pane).and_then(|p| p.agent.as_deref()) else {
            return;
        };
        let id = agent.id.clone();
        if let Some(run) = self
            .schedules
            .runs
            .iter()
            .rev()
            .find(|r| r.agent.as_deref() == Some(&id) && r.status == RunStatus::Limit)
        {
            let mut run = run.clone();
            run.status = RunStatus::Running;
            run.ended_ms = None;
            self.put_run(run);
        }
    }

    /// History was purged: run summaries of those agents go too, and so do
    /// failure reasons taken from their output.
    pub(super) fn runs_forget(&mut self, agents: Option<&[String]>) {
        let forget: Vec<RunMeta> = self
            .schedules
            .runs
            .iter()
            .filter(|r| r.summary.is_some() || agent_reason(r))
            .filter(|r| agents.is_none_or(|a| r.agent.as_ref().is_some_and(|id| a.contains(id))))
            .cloned()
            .collect();
        for mut run in forget {
            run.summary = None;
            if agent_reason(&run) {
                run.reason = Some(PURGED_REASON.into());
            }
            self.put_run(run);
        }
    }
}

/// Reasons perch itself gives a run that had an agent; any other reason on
/// such a run is the agent's own text (a failed turn's message).
const PERCH_REASONS: [&str; 4] = [
    "the pane was closed",
    "the agent stopped",
    "perch restarted during the run",
    PURGED_REASON,
];
const PURGED_REASON: &str = "the turn failed (details purged with the history)";

fn agent_reason(run: &RunMeta) -> bool {
    run.agent.is_some()
        && run
            .reason
            .as_deref()
            .is_some_and(|r| !PERCH_REASONS.contains(&r))
}

#[cfg(test)]
mod tests {
    use super::super::agent_panes::tests::Harness;
    use super::super::cron;
    use super::*;
    use crate::proto::{ClientMsg, Request};

    /// 2027-01-15 08:00 UTC.
    const T0: u64 = 1_800_000_000;

    fn harness(name: &str, store: bool) -> Harness {
        let mut h = if store {
            Harness::with_store(name)
        } else {
            Harness::new(name)
        };
        h.server.zone = cron::utc;
        h.server.clock = Some((T0 - 3600) * 1000);
        h
    }

    fn at(h: &mut Harness, secs: u64) {
        h.server.clock = Some(secs * 1000);
        h.server.tick();
    }

    fn spec(h: &Harness, name: &str, cron: &str, prompt: &str) -> ScheduleSpec {
        ScheduleSpec {
            id: None,
            name: name.into(),
            cron: cron.into(),
            preset: "fake-agent".into(),
            prompt: prompt.into(),
            cwd: h.dir.clone(),
            enabled: true,
            rev: 0,
        }
    }

    fn add(h: &mut Harness, name: &str, cron: &str, prompt: &str) -> u64 {
        let spec = spec(h, name, cron, prompt);
        h.server.schedule_save(spec).unwrap().spec.id.unwrap()
    }

    fn runs(h: &Harness, id: u64) -> Vec<RunMeta> {
        h.server
            .schedules
            .runs
            .iter()
            .filter(|r| r.schedule == id)
            .cloned()
            .collect()
    }

    fn wait_status(h: &mut Harness, id: u64, status: RunStatus) {
        h.pump("run status", |s| {
            s.schedules
                .runs
                .iter()
                .rev()
                .find(|r| r.schedule == id)
                .is_some_and(|r| r.status == status)
        });
    }

    #[test]
    fn a_schedule_runs_on_time_and_keeps_its_run() {
        let mut h = harness("sched-run", false);
        let id = add(&mut h, "nightly", "0 8 * * *", "summarise");
        let meta = &h.server.schedule_metas()[0];
        assert_eq!(meta.next_run, Some(T0 * 1000));
        at(&mut h, T0 - 1);
        assert!(runs(&h, id).is_empty());
        at(&mut h, T0);
        let run = runs(&h, id).pop().unwrap();
        assert_eq!(run.status, RunStatus::Running);
        assert_eq!(run.scheduled_ms, T0 * 1000);
        let pane = run.pane.unwrap();
        assert!(
            h.server
                .workspaces
                .iter()
                .any(|w| w.name.as_deref() == Some("nightly"))
        );
        wait_status(&mut h, id, RunStatus::Done);
        let run = runs(&h, id).pop().unwrap();
        assert_eq!(run.summary.as_deref(), Some("echo: summarise"));
        assert!(run.ended_ms.is_some());
        let meta = &h.server.schedule_metas()[0];
        assert_eq!(meta.runs[0].pane, Some(pane), "a run links to its pane");
        assert_eq!(meta.next_run, Some((T0 + 86400) * 1000));
        // Once per slot.
        at(&mut h, T0 + 30);
        assert_eq!(runs(&h, id).len(), 1);
        // The next run closes this finished run's pane.
        at(&mut h, T0 + 86400);
        assert_eq!(runs(&h, id).len(), 2);
        assert!(!h.server.panes.contains_key(&pane));
    }

    #[test]
    fn a_run_waits_for_approval_in_the_inbox_and_blocks_the_next() {
        let mut h = harness("sched-ask", false);
        let id = add(&mut h, "ask", "*/5 * * * *", "touch made.txt");
        at(&mut h, T0);
        wait_status(&mut h, id, RunStatus::NeedsYou);
        let pane = runs(&h, id)[0].pane.unwrap();
        assert!(h.server.panes[&pane].ring.is_some(), "rings for the inbox");
        at(&mut h, T0 + 300);
        let second = runs(&h, id).pop().unwrap();
        assert_eq!(second.status, RunStatus::Skipped);
        assert_eq!(
            second.reason.as_deref(),
            Some("the previous run is still going")
        );
        let skipped = h.server.schedule_run_now(id, None).unwrap();
        assert_eq!(skipped.status, RunStatus::Skipped);
        // Nothing approved it.
        assert!(!h.dir.join("made.txt").exists());
        let log = std::fs::read_to_string(h.dir.join("fake.log")).unwrap();
        assert!(!log.contains("\"answer\""));
    }

    #[test]
    fn at_most_max_concurrent_runs_go_at_once() {
        let mut h = harness("sched-max", false);
        h.server.cfg.schedules.max_concurrent = 1;
        let a = add(&mut h, "a", "0 8 * * *", "hang");
        let b = add(&mut h, "b", "0 8 * * *", "hang");
        at(&mut h, T0);
        assert_eq!(runs(&h, a)[0].status, RunStatus::Running);
        let skipped = &runs(&h, b)[0];
        assert_eq!(skipped.status, RunStatus::Skipped);
        assert!(skipped.reason.as_deref().unwrap().contains("at most 1"));
        assert_eq!(h.server.panes.len(), 1);
    }

    #[test]
    fn missed_runs_start_once_within_the_grace_window_after_a_restart() {
        let mut h = harness("sched-missed", true);
        h.server.clock = Some((T0 - 3660) * 1000);
        let every5 = add(&mut h, "every5", "*/5 * * * *", "tick");
        let daily = add(&mut h, "daily", "0 8 * * *", "daily");
        let early = add(&mut h, "early", "15 7 * * *", "early");
        let hang = add(&mut h, "hang", "0 7 * * *", "hang");
        at(&mut h, T0 - 3600);
        wait_status(&mut h, hang, RunStatus::NeedsYou);
        // The daemon is down from 07:00 to 08:30.
        let mut h = h.restart();
        h.server.zone = cron::utc;
        assert_eq!(h.server.schedules.list.len(), 4);
        let going = runs(&h, hang).pop().unwrap();
        assert_eq!(going.status, RunStatus::Failed);
        assert_eq!(
            going.reason.as_deref(),
            Some("perch restarted during the run")
        );
        at(&mut h, T0 + 1800);
        // 17 missed slots: one run, for the newest.
        let r: Vec<RunMeta> = runs(&h, every5)
            .into_iter()
            .filter(|r| r.scheduled_ms > (T0 - 3600) * 1000)
            .collect();
        assert_eq!(r.len(), 1, "{r:?}");
        assert_eq!(r[0].scheduled_ms, (T0 + 1800) * 1000);
        assert_eq!(r[0].status, RunStatus::Running);
        let r = runs(&h, daily);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].scheduled_ms, T0 * 1000);
        // 07:15 is 75 minutes ago, beyond the hour of grace.
        let r = runs(&h, early);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].status, RunStatus::Skipped);
        assert_eq!(
            r[0].reason.as_deref(),
            Some("missed while perch was not running")
        );
        let count = runs(&h, every5).len();
        at(&mut h, T0 + 1801);
        assert_eq!(runs(&h, every5).len(), count, "never a burst");
    }

    #[test]
    fn schedules_and_runs_survive_a_restart() {
        let mut h = harness("sched-persist", true);
        let id = add(&mut h, "keep", "0 8 * * *", "persist");
        at(&mut h, T0);
        wait_status(&mut h, id, RunStatus::Done);
        let before = h.server.schedule_metas();
        let mut h = h.restart();
        h.server.zone = cron::utc;
        h.server.clock = Some((T0 + 60) * 1000);
        let mut after = h.server.schedule_metas();
        let mut before = before;
        for m in before.iter_mut().chain(after.iter_mut()) {
            for r in &mut m.runs {
                r.pane = None;
            }
        }
        assert_eq!(after, before);
        h.server.schedule_delete(id, None).unwrap();
        let h = h.restart();
        assert!(h.server.schedule_metas().is_empty());
    }

    #[test]
    fn ids_are_never_reused_and_stale_revisions_are_refused() {
        let mut h = harness("sched-ids", true);
        let a = add(&mut h, "a", "0 8 * * *", "a");
        let b = add(&mut h, "b", "0 8 * * *", "b");
        h.server.schedule_delete(b, None).unwrap();
        let c = add(&mut h, "c", "0 8 * * *", "c");
        assert_eq!((a, b, c), (1, 2, 3));
        // The newest id is gone too, and the daemon restarts.
        h.server.schedule_delete(c, None).unwrap();
        let mut h = h.restart();
        h.server.zone = cron::utc;
        let d = add(&mut h, "d", "0 8 * * *", "d");
        assert_eq!(d, 4, "an id is never handed out twice");
        // A client acting on an old copy of `a` is refused.
        let loaded = h.server.schedule_metas()[0].spec.clone();
        assert_eq!((loaded.id, loaded.rev), (Some(a), 1));
        let mut edit = loaded.clone();
        edit.prompt = "edited".into();
        let saved = h.server.schedule_save(edit.clone()).unwrap().spec;
        assert_eq!(saved.rev, 2);
        let err = h.server.schedule_save(edit).unwrap_err();
        assert!(err.contains("changed since it was loaded"), "{err}");
        let err = h.server.schedule_run_now(a, Some(1)).unwrap_err();
        assert!(err.contains("changed since"), "{err}");
        let err = h.server.schedule_delete(a, Some(1)).unwrap_err();
        assert!(err.contains("changed since"), "{err}");
        let err = h.server.schedule_enable(a, false, 1).unwrap_err();
        assert!(err.contains("changed since"), "{err}");
        // The toggle changes `enabled` and nothing else.
        let off = h.server.schedule_enable(a, false, 2).unwrap().spec;
        assert_eq!(
            off,
            ScheduleSpec {
                enabled: false,
                rev: 3,
                ..saved
            }
        );
        let reply = h.server.request(Request::ScheduleEnable {
            id: a,
            enabled: true,
            rev: 3,
        });
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["schedule"]["enabled"], true);
        assert_eq!(reply["schedule"]["prompt"], "edited");
        h.server.schedule_delete(a, Some(4)).unwrap();
    }

    #[test]
    fn a_far_away_slot_is_not_searched_again_every_second() {
        let mut h = harness("sched-yearly", false);
        add(&mut h, "yearly", "@yearly", "happy new year");
        let calls = || cron::NEXT_AFTER_CALLS.with(|c| c.get());
        at(&mut h, T0);
        let before = calls();
        for secs in 1..=120 {
            at(&mut h, T0 + secs);
        }
        assert_eq!(calls(), before, "the next slot comes from the cache");
    }

    #[test]
    fn a_clock_that_moved_back_does_not_silence_a_schedule() {
        let mut h = harness("sched-clock", false);
        let id = add(&mut h, "daily", "0 8 * * *", "daily");
        // The clock jumps ten days ahead, then back.
        at(&mut h, T0 + 10 * 86400 + 30);
        wait_status(&mut h, id, RunStatus::Done);
        at(&mut h, T0 - 1800);
        let back = runs(&h, id).pop().unwrap();
        assert_eq!(back.status, RunStatus::Skipped);
        assert_eq!(back.reason.as_deref(), Some("clock moved back"));
        assert_eq!(h.server.schedules.list[0].checked, (T0 - 1800) as i64);
        // Today's 08:00 runs as usual.
        at(&mut h, T0);
        let run = runs(&h, id).pop().unwrap();
        assert_eq!(run.scheduled_ms, T0 * 1000);
        assert_eq!(run.status, RunStatus::Running);
        // Small steps back (within the slack) change nothing.
        let count = runs(&h, id).len();
        at(&mut h, T0 + 100);
        at(&mut h, T0 + 50);
        assert_eq!(runs(&h, id).len(), count);
    }

    #[test]
    fn schedules_follow_the_agent_rules() {
        let mut h = harness("sched-rules", false);
        let mut bad = spec(&h, "x", "0 8 * * *", "p");
        bad.cwd = h.dir.join("missing");
        assert!(
            h.server
                .schedule_save(bad.clone())
                .unwrap_err()
                .contains("not a folder")
        );
        bad.cwd = "relative".into();
        assert!(
            h.server
                .schedule_save(bad)
                .unwrap_err()
                .contains("absolute")
        );
        let mut shell = spec(&h, "x", "0 8 * * *", "p");
        shell.preset = "shell".into();
        assert!(
            h.server
                .schedule_save(shell)
                .unwrap_err()
                .contains("not an agent preset")
        );
        let cron = spec(&h, "x", "61 8 * * *", "p");
        assert!(h.server.schedule_save(cron).is_err());
        let empty = spec(&h, "x", "0 8 * * *", " ");
        assert!(h.server.schedule_save(empty).is_err());
        // A folder removed after saving: the run fails, nothing falls back.
        let gone = h.dir.join("gone");
        std::fs::create_dir(&gone).unwrap();
        let mut s = spec(&h, "gone", "0 8 * * *", "p");
        s.cwd = gone.clone();
        let id = h.server.schedule_save(s).unwrap().spec.id.unwrap();
        std::fs::remove_dir(&gone).unwrap();
        let run = h.server.schedule_run_now(id, None).unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        assert!(run.reason.unwrap().contains("not a folder"));
        assert!(h.server.panes.is_empty());
        // Changing schedules is refused inside panes; listing is read access.
        let save = Request::ScheduleSave {
            schedule: spec(&h, "x", "0 8 * * *", "p"),
        };
        assert!(save.refused_in_pane());
        assert!(Request::ScheduleRun { id, rev: None }.refused_in_pane());
        assert!(Request::ScheduleDelete { id, rev: None }.refused_in_pane());
        assert!(
            Request::ScheduleEnable {
                id,
                enabled: false,
                rev: 1
            }
            .refused_in_pane()
        );
        assert!(!Request::ScheduleList.refused_in_pane());
        assert!(!Request::ScheduleGet { id }.refused_in_pane());
        assert_eq!(
            super::super::remote::access(&ClientMsg::ScheduleSubscribe),
            crate::auth::Access::Read
        );
    }

    #[test]
    fn the_folder_is_stored_resolved_and_a_swapped_link_fails_the_run() {
        use std::os::unix::fs::symlink;
        let mut h = harness("sched-cwd", false);
        let real = h.dir.join("real");
        let other = h.dir.join("other");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&other).unwrap();
        let real = std::fs::canonicalize(&real).unwrap();
        symlink(&real, h.dir.join("link")).unwrap();
        let mut s = spec(&h, "linked", "0 8 * * *", "p");
        s.cwd = h.dir.join("link");
        let saved = h.server.schedule_save(s).unwrap().spec;
        assert_eq!(saved.cwd, real, "stored resolved");
        // After saving, the folder is replaced by a link to another one.
        std::fs::rename(&real, h.dir.join("real-old")).unwrap();
        symlink(&other, &real).unwrap();
        let run = h.server.schedule_run_now(saved.id.unwrap(), None).unwrap();
        assert_eq!(run.status, RunStatus::Failed);
        let reason = run.reason.unwrap();
        assert!(reason.contains("now resolves to"), "{reason}");
        assert!(h.server.panes.is_empty());
    }

    #[test]
    fn watchers_get_clipped_prompts_and_get_has_the_whole_one() {
        let mut h = harness("sched-clip", false);
        let long = "é".repeat(300);
        let id = add(&mut h, "long", "0 8 * * *", &long);
        add(&mut h, "short", "0 8 * * *", "short");
        let watched = h.server.watched_metas();
        assert_eq!(watched[0].spec.prompt.chars().count(), SENT_PROMPT);
        assert!(watched[0].prompt_clipped);
        assert_eq!(watched[1].spec.prompt, "short");
        assert!(!watched[1].prompt_clipped);
        let wire = serde_json::to_value(&watched[1]).unwrap();
        assert!(wire.get("prompt_clipped").is_none());
        let reply = h.server.request(Request::ScheduleGet { id });
        assert_eq!(reply["schedule"]["prompt"], long.as_str());
        assert!(reply["schedule"].get("prompt_clipped").is_none());
        // Fetching the whole prompt is a request: full scope only.
        let msg = ClientMsg::Request {
            id: 1,
            req: Request::ScheduleGet { id },
        };
        assert!(
            crate::auth::Scope::View
                .check(super::super::remote::access(&msg))
                .is_err()
        );
    }

    #[test]
    fn purging_history_drops_run_summaries() {
        let mut h = harness("sched-purge", true);
        let id = add(&mut h, "p", "0 8 * * *", "secret");
        at(&mut h, T0);
        wait_status(&mut h, id, RunStatus::Done);
        assert!(runs(&h, id)[0].summary.is_some());
        // A failed turn keeps the agent's error text as its reason.
        let mut failed = runs(&h, id)[0].clone();
        failed.id = 99;
        failed.status = RunStatus::Failed;
        failed.reason = Some("API error: secret token abc".into());
        h.server.put_run(failed);
        let mut closed = runs(&h, id)[0].clone();
        closed.id = 100;
        closed.status = RunStatus::Failed;
        closed.summary = None;
        closed.reason = Some("the pane was closed".into());
        h.server.put_run(closed);
        h.server.agents_purge(None).unwrap();
        let r = runs(&h, id);
        assert!(r.iter().all(|r| r.summary.is_none()), "{r:?}");
        assert_eq!(r[1].reason.as_deref(), Some(PURGED_REASON));
        assert_eq!(r[2].reason.as_deref(), Some("the pane was closed"));
        let h = h.restart();
        let r = &h.server.schedules.runs;
        assert!(r.iter().all(|r| r.summary.is_none()));
        assert!(
            !r.iter()
                .any(|r| r.reason.as_deref().is_some_and(|t| t.contains("secret")))
        );
    }

    #[test]
    fn a_parked_run_blocks_its_next_slots_instead_of_piling_up_panes() {
        let mut h = harness("sched-limit-pile", false);
        let prompt = format!("limit {}", T0 + 7200);
        let id = add(&mut h, "every5", "*/5 * * * *", &prompt);
        at(&mut h, T0);
        wait_status(&mut h, id, RunStatus::Limit);
        // Five more slots while it is parked: skipped, no new panes.
        for slot in 1..=5 {
            at(&mut h, T0 + slot * 300);
        }
        let r = runs(&h, id);
        assert_eq!(r.len(), 6, "{r:?}");
        assert_eq!(r[0].status, RunStatus::Limit);
        for run in &r[1..] {
            assert_eq!(run.status, RunStatus::Skipped);
            assert_eq!(
                run.reason.as_deref(),
                Some("the previous run is parked at a usage limit")
            );
        }
        assert_eq!(h.server.panes.len(), 1);
        // Run now follows the same rule.
        assert_eq!(
            h.server.schedule_run_now(id, None).unwrap().status,
            RunStatus::Skipped
        );
        // Closing the parked pane ends its run, and the next slot runs.
        let pane = r[0].pane.unwrap();
        h.server.close_pane(pane);
        at(&mut h, T0 + 1801);
        let parked = &runs(&h, id)[0];
        assert_eq!(parked.status, RunStatus::Failed);
        assert_eq!(parked.reason.as_deref(), Some("the pane was closed"));
        // The 08:30 slot, handled in the same check, starts again.
        let next = runs(&h, id).pop().unwrap();
        assert_eq!(next.scheduled_ms, (T0 + 1800) * 1000);
        assert_eq!(next.status, RunStatus::Running);
        assert_eq!(h.server.panes.len(), 1);
    }

    #[test]
    fn parked_runs_count_toward_max_concurrent_so_resumes_respect_it() {
        let mut h = harness("sched-limit-cap", false);
        h.server.cfg.schedules.max_concurrent = 2;
        let prompt = format!("limit {}", T0 + 600);
        let a = add(&mut h, "a", "0 8 * * *", &prompt);
        let b = add(&mut h, "b", "0 8 * * *", &prompt);
        let c = add(&mut h, "c", "1 8 * * *", "later");
        at(&mut h, T0);
        wait_status(&mut h, a, RunStatus::Limit);
        wait_status(&mut h, b, RunStatus::Limit);
        at(&mut h, T0 + 60);
        let skipped = &runs(&h, c)[0];
        assert_eq!(skipped.status, RunStatus::Skipped);
        assert!(skipped.reason.as_deref().unwrap().contains("at most 2"));
        assert_eq!(h.server.panes.len(), 2);
        // Both resume after the reset: still two, never more than the cap.
        at(&mut h, T0 + 660);
        let holding = h
            .server
            .schedules
            .runs
            .iter()
            .filter(|r| r.status.holds_slot())
            .count();
        assert!(holding <= 2, "{holding}");
        wait_status(&mut h, a, RunStatus::Done);
        wait_status(&mut h, b, RunStatus::Done);
    }

    #[test]
    fn a_run_at_a_usage_limit_is_parked_and_goes_on_after_the_reset() {
        let mut h = harness("sched-limit", false);
        let prompt = format!("limit {}", T0 + 600);
        let id = add(&mut h, "limited", "0 8 * * *", &prompt);
        at(&mut h, T0);
        wait_status(&mut h, id, RunStatus::Limit);
        at(&mut h, T0 + 660);
        assert_eq!(runs(&h, id)[0].status, RunStatus::Running);
        wait_status(&mut h, id, RunStatus::Done);
        let run = runs(&h, id).pop().unwrap();
        assert!(
            run.summary
                .unwrap()
                .starts_with("echo: The usage limit has reset")
        );
    }
}
