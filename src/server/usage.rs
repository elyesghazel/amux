//! The plan usage of every provider, and spending a free limit reset (#65).
//!
//! The numbers come from the agent processes (`agent/usage.rs`); the newest
//! report of a provider wins. Spending a reset can't be undone and costs the
//! account something, so only a full-scope client outside every pane may ask,
//! naming the count it saw; there is no legacy, CLI or MCP path, and perch
//! never spends one by itself. One attempt runs per provider at a time, and an
//! attempt that got no definite answer is repeated with the same idempotency
//! key, so a lost reply can't spend a second reset.

use std::collections::BTreeMap;

use serde_json::json;

use super::agent::usage::UsageReport;
use super::handoff::provider_name;
use super::state::Server;
use crate::layout::PaneId;
use crate::proto::{ProviderUsage, ResetAttempt, ResetState};

/// The only provider whose protocol lets a client spend a reset.
const RESETS: &str = "codex";
/// An answer later than this is reported as missing.
const ANSWER_MS: u64 = 60_000;

/// The agent process a report came from: only it can spend that account's
/// resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Source {
    pane: PaneId,
    generation: u64,
}

#[derive(Default)]
struct Entry {
    usage: ProviderUsage,
    source: Option<Source>,
    /// The attempt sent and not definitely answered: who it went to and when
    /// it is given up on (None once given up).
    attempt: Option<(Source, Option<u64>)>,
    /// The idempotency key to repeat until an attempt is definitely answered.
    key: Option<String>,
}

#[derive(Default)]
pub(super) struct UsageBook {
    providers: BTreeMap<String, Entry>,
}

impl UsageBook {
    pub(super) fn list(&self) -> Vec<ProviderUsage> {
        self.providers.values().map(|e| e.usage.clone()).collect()
    }
}

impl Entry {
    fn finish(&mut self, state: ResetState, message: &str) {
        self.usage.reset = Some(ResetAttempt {
            state,
            message: message.into(),
        });
    }
}

fn new_key() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| format!("no random bytes: {e}"))?;
    // A version 4 UUID, which is what Codex recommends.
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

impl Server {
    /// Take what the agent in `pane` last reported about its plan.
    pub(super) fn usage_take(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        let report = agent.usage_report.take();
        let answer = agent.reset_answer.take();
        let provider = agent.spec.provider.clone();
        let source = Source {
            pane,
            generation: agent.generation,
        };
        let mut changed = false;
        if let Some(answer) = answer {
            changed |= self.reset_answered(&provider, source, answer);
        }
        if let Some(report) = report {
            changed |= self.usage_report(provider, source, report);
        }
        if changed {
            self.publish_state();
        }
    }

    fn usage_report(&mut self, provider: String, source: Source, report: UsageReport) -> bool {
        let now = self.wall_ms() / 1000;
        let entry = self.usage.providers.entry(provider.clone()).or_default();
        let before = entry.usage.clone();
        entry.usage.provider = provider;
        if report.whole {
            entry.usage.windows = report.windows;
            entry.usage.resets = report.resets;
            entry.source = Some(source);
        } else {
            for new in report.windows {
                match entry.usage.windows.iter_mut().find(|w| w.kind == new.kind) {
                    Some(old) => *old = new,
                    None => entry.usage.windows.push(new),
                }
            }
        }
        if entry.usage.windows == before.windows && entry.usage.resets == before.resets {
            return false;
        }
        entry.usage.updated_at = now;
        true
    }

    /// Spend one free limit reset of `provider`. `expect` is the count the
    /// person saw when confirming. The caller made sure the client is full
    /// scope and outside every pane.
    pub fn usage_reset(&mut self, provider: &str, expect: u32) -> Result<(), String> {
        let name = provider_name(provider);
        if provider != RESETS {
            return Err(format!("{name} doesn't let perch spend limit resets"));
        }
        let now = self.wall_ms();
        let entry = self
            .usage
            .providers
            .get(provider)
            .ok_or_else(|| format!("{name} has reported no free reset"))?;
        if matches!(entry.attempt, Some((_, Some(_)))) {
            return Err("a reset is already being used".into());
        }
        let count = entry.usage.resets.unwrap_or(0);
        if count == 0 {
            return Err(format!("{name} has no free reset to use"));
        }
        if count != expect {
            return Err(format!(
                "the number of free resets is now {count}: look again before using one"
            ));
        }
        let source = entry
            .source
            .filter(|s| {
                self.panes
                    .get(&s.pane)
                    .and_then(|p| p.agent.as_deref())
                    .is_some_and(|a| a.generation == s.generation && a.spec.provider == provider)
            })
            .ok_or_else(|| {
                format!("the {name} agent that reported the resets is gone: prompt one first")
            })?;
        let key = match entry.key.clone() {
            Some(key) => key,
            None => new_key()?,
        };
        self.agent_mut(source.pane)?.codex_reset_limits(&key)?;
        let entry = self.usage.providers.get_mut(provider).unwrap();
        entry.key = Some(key);
        entry.attempt = Some((source, Some(now + ANSWER_MS)));
        entry.finish(ResetState::Pending, "Using a free reset…");
        self.agent_emit(
            source.pane,
            vec![json!({"kind": "notice", "level": "info",
                "text": "Using one free usage limit reset."})],
        );
        self.publish_state();
        Ok(())
    }

    fn reset_answered(
        &mut self,
        provider: &str,
        source: Source,
        answer: Result<String, String>,
    ) -> bool {
        let Some(entry) = self.usage.providers.get_mut(provider) else {
            return false;
        };
        if entry.attempt.is_none_or(|(to, _)| to != source) {
            return false;
        }
        entry.attempt = None;
        let (state, message, resume) = match answer.as_deref() {
            Ok("reset" | "alreadyRedeemed") => {
                entry.key = None;
                entry.usage.resets = entry.usage.resets.map(|n| n.saturating_sub(1));
                (ResetState::Done, "Limit reset used.".to_string(), true)
            }
            Ok("nothingToReset") => {
                entry.key = None;
                (
                    ResetState::Failed,
                    "Nothing to reset right now: no reset was used.".into(),
                    false,
                )
            }
            Ok("noCredit") => {
                entry.key = None;
                entry.usage.resets = Some(0);
                (
                    ResetState::Failed,
                    "There is no free reset left.".into(),
                    false,
                )
            }
            // No definite answer: the key stays, so trying again repeats
            // this attempt.
            Ok(other) => (
                ResetState::Failed,
                format!("Codex answered '{other}'. Trying again repeats the same attempt."),
                false,
            ),
            Err(error) => (
                ResetState::Failed,
                format!("Codex could not use a reset: {error}"),
                false,
            ),
        };
        entry.finish(state, &message);
        let level = if resume { "info" } else { "warn" };
        self.agent_emit(
            source.pane,
            vec![json!({"kind": "notice", "level": level, "text": message})],
        );
        if resume {
            self.resume_after_reset(provider, source.pane);
        }
        true
    }

    /// Resume the agents parked on the account whose limit was just reset:
    /// those of `provider` with the environment of `source` (another
    /// `CODEX_HOME` is another account). Codex has no mode perch refuses to
    /// resume.
    fn resume_after_reset(&mut self, provider: &str, source: PaneId) {
        let Some(env) = self
            .panes
            .get(&source)
            .and_then(|p| p.agent.as_deref())
            .map(|a| a.spec.env.clone())
        else {
            return;
        };
        let parked: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| {
                p.agent.as_deref().is_some_and(|a| {
                    a.spec.provider == provider
                        && a.spec.env == env
                        && a.limit.as_ref().is_some_and(|l| l.provider == provider)
                })
            })
            .map(|(&id, _)| id)
            .collect();
        for pane in parked {
            if let Err(error) = self.agent_resume(pane, false) {
                self.agent_emit(
                    pane,
                    vec![json!({"kind": "notice", "level": "error",
                        "text": format!("could not resume after the reset: {error}")})],
                );
            }
        }
    }

    /// Give up on attempts without an answer, and forget the resets of agents
    /// that are gone.
    pub(super) fn usage_due(&mut self) {
        let now = self.wall_ms();
        let mut changed = false;
        for entry in self.usage.providers.values_mut() {
            let alive = |s: Source| {
                self.panes
                    .get(&s.pane)
                    .and_then(|p| p.agent.as_deref())
                    .is_some_and(|a| a.generation == s.generation && a.running())
            };
            if let Some((to, Some(deadline))) = entry.attempt
                && (now >= deadline || !alive(to))
            {
                entry.attempt = Some((to, None));
                entry.finish(
                    ResetState::Failed,
                    "No answer from Codex. Trying again repeats the same attempt.",
                );
                changed = true;
            }
            if entry.source.is_some_and(|s| !alive(s)) {
                entry.source = None;
                changed |= entry.usage.resets.take().is_some();
            }
        }
        if changed {
            self.publish_state();
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::super::agent_panes::tests::Harness;
    use super::*;
    use crate::proto::{Command, ServerMsg, UsageWindow};

    /// Reset time the fake Codex reports (Unix seconds).
    const RESETS: u64 = 1_767_225_600;

    /// A harness whose fake Codex holds `resets` credits and answers a
    /// consume with `outcome`.
    fn harness(name: &str, resets: &str, outcome: &str) -> Harness {
        let mut h = Harness::new(name);
        h.server.clock = Some((RESETS - 3600) * 1000);
        for preset in &mut h.server.cfg.presets {
            if preset.name == "fake-codex" {
                preset.env.insert("FAKE_RESETS".into(), resets.into());
                preset
                    .env
                    .insert("FAKE_RESET_OUTCOME".into(), outcome.into());
            }
        }
        h
    }

    fn usage(server: &Server, provider: &str) -> Option<ProviderUsage> {
        let ServerMsg::State { usage, .. } = server.state_message() else {
            unreachable!()
        };
        usage.into_iter().find(|u| u.provider == provider)
    }

    fn log(h: &Harness, key: &str) -> Vec<Value> {
        std::fs::read_to_string(h.dir.join("fake.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter_map(|v| v.get(key).cloned())
            .collect()
    }

    fn keys(h: &Harness) -> Vec<String> {
        log(h, "consume")
            .iter()
            .map(|c| c["idempotencyKey"].as_str().unwrap().to_string())
            .collect()
    }

    /// A Codex agent parked at its limit, with `resets` credits reported.
    fn parked(h: &mut Harness, resets: u32) -> PaneId {
        let pane = h.new_codex(Some("limit"));
        h.pump("a parked agent with resets", |s| {
            s.panes[&pane].agent.as_deref().unwrap().limit.is_some()
                && usage(s, "codex").is_some_and(|u| u.resets == Some(resets))
        });
        pane
    }

    fn state(server: &Server) -> Option<ResetState> {
        usage(server, "codex")?.reset.map(|r| r.state)
    }

    #[test]
    fn claude_reports_its_windows_and_no_resets() {
        let mut h = Harness::new("usage-claude");
        h.new_agent();
        h.pump("claude usage", |s| usage(s, "claude").is_some());
        let u = usage(&h.server, "claude").unwrap();
        assert_eq!(
            u.windows,
            [
                UsageWindow {
                    kind: "five_hour".into(),
                    used: 42,
                    resets_at: Some(1_767_283_200)
                },
                UsageWindow {
                    kind: "weekly".into(),
                    used: 61,
                    resets_at: Some(1_767_636_000)
                },
            ]
        );
        assert_eq!(u.resets, None);
        let asked = &log(&h, "usage_request")[0];
        assert_eq!(asked["skip_behaviors"], true);
        let refused = h.server.usage_reset("claude", 1).unwrap_err();
        assert!(refused.contains("doesn't let perch"), "{refused}");
    }

    #[test]
    fn using_a_reset_spends_one_and_resumes_the_parked_agent() {
        let mut h = harness("usage-reset", "2", "reset");
        let pane = parked(&mut h, 2);
        let u = usage(&h.server, "codex").unwrap();
        assert_eq!((u.windows[0].used, u.windows[1].used), (100, 78));
        assert!(h.server.usage_reset("codex", 1).is_err(), "a stale count");
        assert!(keys(&h).is_empty());
        h.server.usage_reset("codex", 2).unwrap();
        assert_eq!(state(&h.server), Some(ResetState::Pending));
        let busy = h.server.usage_reset("codex", 2).unwrap_err();
        assert!(busy.contains("already being used"), "{busy}");
        h.pump("the reset and the resumed turn", |s| {
            state(s) == Some(ResetState::Done)
                && s.panes[&pane].agent.as_deref().unwrap().limit.is_none()
                && usage(s, "codex").is_some_and(|u| u.windows[0].used < 100)
        });
        h.pump("the resumed reply", |s| {
            s.panes[&pane]
                .agent
                .as_deref()
                .unwrap()
                .in_memory(0, 10_000)
                .unwrap()
                .iter()
                .any(|(_, j)| j.contains("echo: The usage limit has reset"))
        });
        assert_eq!(usage(&h.server, "codex").unwrap().resets, Some(1));
        assert_eq!(keys(&h).len(), 1);
        assert_eq!(keys(&h)[0].len(), 36);
    }

    #[test]
    fn an_attempt_without_a_definite_answer_is_repeated_with_its_key() {
        for outcome in ["silent", "error"] {
            let mut h = harness(&format!("usage-{outcome}"), "1", outcome);
            parked(&mut h, 1);
            h.server.usage_reset("codex", 1).unwrap();
            if outcome == "silent" {
                h.pump("the request", |_| true);
                h.server.clock = Some((RESETS - 3600) * 1000 + ANSWER_MS);
                h.server.usage_due();
            } else {
                h.pump("the error", |s| state(s) == Some(ResetState::Failed));
            }
            assert_eq!(state(&h.server), Some(ResetState::Failed));
            h.server.usage_reset("codex", 1).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while keys(&h).len() < 2 {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(keys(&h)[0], keys(&h)[1], "{outcome}");
        }
    }

    #[test]
    fn a_definite_refusal_ends_the_attempt() {
        let mut h = harness("usage-nothing", "1", "nothingToReset");
        let pane = parked(&mut h, 1);
        for _ in 0..2 {
            h.server.usage_reset("codex", 1).unwrap();
            h.pump("the refusal", |s| state(s) == Some(ResetState::Failed));
        }
        assert_ne!(keys(&h)[0], keys(&h)[1], "each attempt is its own");
        assert!(
            h.server.panes[&pane]
                .agent
                .as_deref()
                .unwrap()
                .limit
                .is_some()
        );
    }

    #[test]
    fn resets_go_with_the_agent_that_reported_them() {
        let mut h = harness("usage-gone", "1", "reset");
        let pane = parked(&mut h, 1);
        h.server.close_pane(pane);
        let gone = h.server.usage_reset("codex", 1).unwrap_err();
        assert!(gone.contains("is gone"), "{gone}");
        h.server.usage_due();
        assert_eq!(usage(&h.server, "codex").unwrap().resets, None);
        assert!(keys(&h).is_empty());
    }

    #[test]
    fn a_client_inside_a_pane_may_not_use_a_reset() {
        let mut h = harness("usage-pane", "1", "reset");
        parked(&mut h, 1);
        h.attach_as(7, true);
        let command = Command::UsageReset {
            provider: "codex".into(),
            expect: 1,
        };
        let refused = h.server.command(7, command).unwrap_err();
        assert!(refused.contains("refused inside a perch pane"), "{refused}");
        assert!(keys(&h).is_empty());
        assert_eq!(state(&h.server), None);
    }
}
