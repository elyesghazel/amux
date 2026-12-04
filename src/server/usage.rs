//! The plan usage of every account, and spending a free limit reset (#65).
//!
//! The numbers come from the agent processes (`agent/usage.rs`). Agents with
//! the same provider, program and environment are one account (another
//! `CODEX_HOME` is another one); the newest report of an account wins.
//! Spending a reset can't be undone and costs the account something, so only a
//! full-scope client outside every pane may ask, naming the account and the
//! count it saw; there is no legacy, CLI or MCP path, and perch never spends
//! one by itself. One attempt runs per account at a time, and an attempt that
//! got no definite answer is repeated with the same idempotency key to that
//! account only, so a lost reply can't spend a second reset.

use serde_json::json;

use super::agent::AgentSpec;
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

/// What makes two agents the same account.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Account {
    provider: String,
    program: Vec<String>,
    env: Vec<(String, String)>,
}

impl Account {
    fn of(spec: &AgentSpec) -> Self {
        Self {
            provider: spec.provider.clone(),
            program: spec.program.clone(),
            env: spec.env.clone(),
        }
    }

    fn is(&self, spec: &AgentSpec) -> bool {
        self.provider == spec.provider && self.program == spec.program && self.env == spec.env
    }
}

struct Entry {
    account: Account,
    usage: ProviderUsage,
    source: Option<Source>,
    /// The attempt sent and not definitely answered: who it went to and when
    /// it is given up on (None once given up).
    attempt: Option<(Source, Option<u64>)>,
    /// The idempotency key to repeat until an attempt is definitely answered.
    key: Option<String>,
}

/// One entry per account that reported, in the order they first did. Accounts
/// come from presets, so there are only a few.
#[derive(Default)]
pub(super) struct UsageBook {
    accounts: Vec<Entry>,
}

impl Entry {
    fn finish(&mut self, state: ResetState, message: &str) {
        self.usage.reset = Some(ResetAttempt {
            state,
            message: message.into(),
        });
    }
}

fn new_id() -> Result<String, String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| format!("no random bytes: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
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
    /// The accounts and their agents, for the state message.
    pub(super) fn usage_list(&self) -> Vec<ProviderUsage> {
        self.usage
            .accounts
            .iter()
            .map(|entry| {
                let mut agents: Vec<PaneId> = self
                    .panes
                    .iter()
                    .filter(|(_, p)| {
                        p.agent
                            .as_deref()
                            .is_some_and(|a| entry.account.is(&a.spec))
                    })
                    .map(|(&id, _)| id)
                    .collect();
                agents.sort_unstable();
                ProviderUsage {
                    agents,
                    ..entry.usage.clone()
                }
            })
            .collect()
    }

    /// Take what the agent in `pane` last reported about its plan. New numbers
    /// go out with the next refresh, so a flood of usage lines costs no state
    /// broadcast per line; only the answer to a reset is published at once.
    pub(super) fn usage_take(&mut self, pane: PaneId) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        let report = agent.usage_report.take();
        let answer = agent.reset_answer.take();
        if report.is_none() && answer.is_none() {
            return;
        }
        let account = Account::of(&agent.spec);
        let label = agent.preset.clone();
        let source = Source {
            pane,
            generation: agent.generation,
        };
        let answered = answer.is_some_and(|answer| self.reset_answered(source, answer));
        if let Some(report) = report {
            self.usage_report(account, label, source, report);
        }
        if answered {
            self.publish_state();
        }
    }

    fn usage_report(
        &mut self,
        account: Account,
        label: String,
        source: Source,
        report: UsageReport,
    ) {
        let now = self.wall_ms() / 1000;
        let at = match self
            .usage
            .accounts
            .iter()
            .position(|e| e.account == account)
        {
            Some(at) => at,
            None => {
                // Without random bytes there is no id to name it by.
                let Ok(id) = new_id() else {
                    return;
                };
                self.usage.accounts.push(Entry {
                    usage: ProviderUsage {
                        provider: account.provider.clone(),
                        account: id,
                        ..ProviderUsage::default()
                    },
                    account,
                    source: None,
                    attempt: None,
                    key: None,
                });
                self.usage.accounts.len() - 1
            }
        };
        let entry = &mut self.usage.accounts[at];
        let before = entry.usage.clone();
        entry.usage.label = label;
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
        if entry.usage.windows != before.windows || entry.usage.resets != before.resets {
            entry.usage.updated_at = now;
        }
    }

    /// Spend one free limit reset of `provider`'s `account`. `expect` is the
    /// count the person saw when confirming. The caller made sure the client
    /// is full scope and outside every pane.
    pub fn usage_reset(
        &mut self,
        provider: &str,
        account: &str,
        expect: u32,
    ) -> Result<(), String> {
        let name = provider_name(provider);
        if provider != RESETS {
            return Err(format!("{name} doesn't let perch spend limit resets"));
        }
        let now = self.wall_ms();
        let at = self
            .usage
            .accounts
            .iter()
            .position(|e| e.account.provider == provider && e.usage.account == account)
            .ok_or_else(|| format!("that {name} account is no longer known: look again"))?;
        let entry = &self.usage.accounts[at];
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
                    .is_some_and(|a| a.generation == s.generation && entry.account.is(&a.spec))
            })
            .ok_or_else(|| {
                format!("the {name} agent that reported the resets is gone: prompt one first")
            })?;
        let key = match entry.key.clone() {
            Some(key) => key,
            None => new_key()?,
        };
        self.agent_mut(source.pane)?.codex_reset_limits(&key)?;
        let entry = &mut self.usage.accounts[at];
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

    fn reset_answered(&mut self, source: Source, answer: Result<String, String>) -> bool {
        let Some(entry) = self
            .usage
            .accounts
            .iter_mut()
            .find(|e| e.attempt.is_some_and(|(to, _)| to == source))
        else {
            return false;
        };
        let account = entry.account.clone();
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
            self.resume_after_reset(&account);
        }
        true
    }

    /// Resume the agents parked on the account whose limit was just reset.
    /// Codex has no mode perch refuses to resume.
    fn resume_after_reset(&mut self, account: &Account) {
        let parked: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| {
                p.agent.as_deref().is_some_and(|a| {
                    account.is(&a.spec)
                        && a.limit
                            .as_ref()
                            .is_some_and(|l| l.provider == account.provider)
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
        for entry in &mut self.usage.accounts {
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

    use super::super::agent::Line;
    use super::super::agent_panes::tests::Harness;
    use super::*;
    use crate::proto::{Area, Command, ServerMsg, UsageWindow};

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

    /// Spend a reset of the provider's first account.
    fn reset(server: &mut Server, provider: &str, expect: u32) -> Result<(), String> {
        let account = usage(server, provider).map_or_else(String::new, |u| u.account);
        server.usage_reset(provider, &account, expect)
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
        let refused = reset(&mut h.server, "claude", 1).unwrap_err();
        assert!(refused.contains("doesn't let perch"), "{refused}");
    }

    #[test]
    fn using_a_reset_spends_one_and_resumes_the_parked_agent() {
        let mut h = harness("usage-reset", "2", "reset");
        let pane = parked(&mut h, 2);
        let u = usage(&h.server, "codex").unwrap();
        assert_eq!((u.windows[0].used, u.windows[1].used), (100, 78));
        assert!(reset(&mut h.server, "codex", 1).is_err(), "a stale count");
        assert!(keys(&h).is_empty());
        reset(&mut h.server, "codex", 2).unwrap();
        assert_eq!(state(&h.server), Some(ResetState::Pending));
        let busy = reset(&mut h.server, "codex", 2).unwrap_err();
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
            reset(&mut h.server, "codex", 1).unwrap();
            if outcome == "silent" {
                h.pump("the request", |_| true);
                h.server.clock = Some((RESETS - 3600) * 1000 + ANSWER_MS);
                h.server.usage_due();
            } else {
                h.pump("the error", |s| state(s) == Some(ResetState::Failed));
            }
            assert_eq!(state(&h.server), Some(ResetState::Failed));
            reset(&mut h.server, "codex", 1).unwrap();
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
            reset(&mut h.server, "codex", 1).unwrap();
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
    fn another_environment_is_another_account_with_its_own_reset() {
        let mut h = harness("usage-accounts", "2", "silent");
        let first = parked(&mut h, 2);
        let mut other = h
            .server
            .cfg
            .presets
            .iter()
            .find(|p| p.name == "fake-codex")
            .unwrap()
            .clone();
        other.name = "fake-codex-other".into();
        other.env.insert("FAKE_RESETS".into(), "1".into());
        h.server.cfg.presets.push(other);
        let cwd = h.dir.clone();
        h.server
            .command(
                0,
                Command::NewAgent {
                    provider: Some("codex".into()),
                    preset: Some("fake-codex-other".into()),
                    cwd: Some(cwd),
                    cwd_from: None,
                    model: None,
                    effort: None,
                    prompt: Some("limit".into()),
                    area: Area {
                        width: 80,
                        height: 24,
                    },
                    permission_mode: None,
                    confirm_bypass: false,
                    continue_from: None,
                    chat: None,
                },
            )
            .unwrap();
        let accounts = |s: &Server| {
            let ServerMsg::State { usage, .. } = s.state_message() else {
                unreachable!()
            };
            usage
        };
        h.pump("two accounts", |s| {
            accounts(s).iter().filter(|u| u.resets.is_some()).count() == 2
        });
        let both = accounts(&h.server);
        assert_ne!(both[0].account, both[1].account);
        assert_eq!(both[0].agents, [first]);
        assert_eq!((both[0].resets, both[1].resets), (Some(2), Some(1)));
        assert_eq!(both[1].label, "fake-codex-other");
        let unknown = h.server.usage_reset("codex", "nope", 2).unwrap_err();
        assert!(unknown.contains("no longer known"), "{unknown}");
        // The count of one account doesn't confirm a reset on the other.
        assert!(h.server.usage_reset("codex", &both[1].account, 2).is_err());
        h.server.usage_reset("codex", &both[1].account, 1).unwrap();
        let after = accounts(&h.server);
        assert!(after[0].reset.is_none());
        assert_eq!(
            after[1].reset.as_ref().map(|r| r.state),
            Some(ResetState::Pending)
        );
    }

    #[test]
    fn only_one_read_of_the_limits_is_out_at_a_time() {
        fn settle(h: &mut Harness) {
            let start = std::time::Instant::now();
            h.pump("quiet", |_| start.elapsed().as_millis() > 700);
        }
        let mut h = harness("usage-reads", "1", "reset");
        let pane = parked(&mut h, 1);
        let reads = |h: &Harness| {
            log(h, "request")
                .iter()
                .filter(|m| *m == "account/rateLimits/read")
                .count()
        };
        // Let the reads of the parked turn finish first.
        settle(&mut h);
        let before = reads(&h);
        let agent = h.server.agent_mut(pane).unwrap();
        for _ in 0..50 {
            agent.codex_read_limits();
        }
        settle(&mut h);
        // The one that went out and the one repeat it owes.
        assert_eq!(reads(&h), before + 2);
    }

    #[test]
    fn new_usage_numbers_wait_for_the_refresh() {
        let mut h = harness("usage-flood", "1", "reset");
        let pane = parked(&mut h, 1);
        let start = std::time::Instant::now();
        h.pump("quiet", |_| start.elapsed().as_millis() > 700);
        let generation = h.server.panes[&pane].agent.as_deref().unwrap().generation;
        let rev = h.server.rev;
        for used in [11, 12, 13] {
            let line = serde_json::json!({"method": "account/rateLimits/updated", "params": {
                "rateLimits": {"limitId": "codex", "primary":
                    {"usedPercent": used, "windowDurationMins": 300, "resetsAt": RESETS}}}});
            h.server.agent_line(pane, generation, Line::Json(line));
        }
        assert_eq!(usage(&h.server, "codex").unwrap().windows[0].used, 13);
        assert_eq!(h.server.rev, rev, "no state broadcast per usage line");
    }

    #[test]
    fn resets_go_with_the_agent_that_reported_them() {
        let mut h = harness("usage-gone", "1", "reset");
        let pane = parked(&mut h, 1);
        h.server.close_pane(pane);
        let gone = reset(&mut h.server, "codex", 1).unwrap_err();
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
            account: usage(&h.server, "codex").unwrap().account,
            expect: 1,
        };
        let refused = h.server.command(7, command).unwrap_err();
        assert!(refused.contains("refused inside a perch pane"), "{refused}");
        assert!(keys(&h).is_empty());
        assert_eq!(state(&h.server), None);
    }
}
