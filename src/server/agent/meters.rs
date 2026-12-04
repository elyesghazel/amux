//! The numbers behind an agent pane's meters: context, tokens, cost,
//! compactions and run time (`proto::AgentMeters`). The provider drivers
//! (`agent.rs` for Claude, `codex.rs`) put in what their provider reports;
//! run time is the one thing perch measures itself.

use serde_json::{Value, json};

use crate::proto::{AgentCompaction, AgentCost, AgentMeters};

/// Token counts beyond this are nonsense (and would not fit a JavaScript number
/// once summed).
pub const MAX_TOKENS: u64 = 1 << 50;

/// A token count from a provider message.
pub fn tokens(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n <= MAX_TOKENS)
}

impl AgentMeters {
    /// A turn runs from `now` on, unless one already does.
    pub fn begin_turn(&mut self, now: u64) {
        self.turn_started_ms.get_or_insert(now);
    }

    /// The running turn ended at `now`.
    pub fn end_turn(&mut self, now: u64) {
        if let Some(start) = self.turn_started_ms.take() {
            let took = now.saturating_sub(start);
            self.run_ms = self.run_ms.saturating_add(took);
            self.last_turn_ms = Some(took);
        }
    }

    /// The provider's session cost in US dollars.
    pub fn set_cost(&mut self, usd: f64, provider: &str) {
        if usd.is_finite() && (0.0..1e9).contains(&usd) {
            self.cost = Some(AgentCost {
                micro_usd: (usd * 1e6).round() as u64,
                provider: provider.into(),
            });
        }
    }

    /// Drop what contradicts itself: a compaction point beyond the window
    /// (the numbers are the provider's own, so a misbehaving agent can send
    /// anything).
    pub fn sanitize(&mut self) {
        if let (Some(at), Some(window)) = (self.compact_at, self.context_window)
            && at > window
        {
            self.compact_at = None;
        }
    }

    /// The provider compacted: the context is now `post` tokens, or unknown
    /// until it reports again. Returns the `compaction` event.
    pub fn compacted(
        &mut self,
        trigger: Option<&str>,
        pre: Option<u64>,
        post: Option<u64>,
    ) -> Value {
        self.context_tokens = post;
        let count = self.compaction.as_ref().map_or(0, |c| c.count);
        self.compaction = Some(AgentCompaction {
            // Filled in when the event is numbered.
            event: 0,
            count: count.saturating_add(1),
            trigger: trigger.map(String::from),
            pre_tokens: pre,
            post_tokens: post,
        });
        json!({
            "kind": "compaction",
            "trigger": trigger,
            "pre_tokens": pre,
            "post_tokens": post,
            "context_window": self.context_window,
        })
    }

    /// Another provider session starts in this pane: its context, tokens and
    /// compactions are its own. Run time is the agent's, and the cost stays,
    /// labelled with who reported it.
    pub fn new_session(&mut self) {
        *self = Self {
            cost: self.cost.take(),
            run_ms: self.run_ms,
            last_turn_ms: self.last_turn_ms,
            turn_started_ms: self.turn_started_ms,
            ..Self::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AgentPane, AgentSpec};
    use super::*;
    use crate::layout::PaneId;
    use crate::proto::AgentState;
    use crate::server::agent_panes::tests::Harness;

    fn claude() -> AgentPane {
        AgentPane::new(
            "a".into(),
            AgentSpec {
                provider: "claude".into(),
                program: vec!["claude".into()],
                cwd: None,
                env: Vec::new(),
                model: None,
                effort: None,
                permission_mode: "default".into(),
                chosen_mode: false,
                project_settings: false,
            },
        )
    }

    fn assistant(model: &str, read: u64) -> Value {
        json!({"type": "assistant", "parent_tool_use_id": null, "message": {
            "model": model, "content": [], "usage": {"input_tokens": 2,
            "cache_creation_input_tokens": 100, "cache_read_input_tokens": read,
            "output_tokens": 999}}})
    }

    fn model_usage(window: u64) -> Value {
        json!({"inputTokens": 2, "outputTokens": 8, "cacheReadInputTokens": 20,
               "cacheCreationInputTokens": 10, "contextWindow": window})
    }

    #[test]
    fn claude_context_is_the_main_loops_request_only() {
        let mut agent = claude();
        agent.ingest(assistant("claude-big", 1_000));
        assert_eq!(agent.meters.context_tokens, Some(1_102));
        let mut sub = assistant("claude-small", 50_000);
        sub["parent_tool_use_id"] = "toolu_1".into();
        agent.ingest(sub);
        let mut failed = assistant("claude-big", 70_000);
        failed["error"] = "rate_limit".into();
        agent.ingest(failed);
        agent.ingest(assistant("<synthetic>", 60_000));
        agent.ingest(json!({"type": "assistant", "message": {"content": []}}));
        assert_eq!(agent.meters.context_tokens, Some(1_102));
        assert_eq!(
            agent.meters.context_window, None,
            "no window yet: no percent"
        );
        assert_eq!(agent.meters.cost, None);
    }

    #[test]
    fn claude_results_carry_running_totals_and_the_window() {
        let mut agent = claude();
        agent.ingest(assistant("claude-big", 1_000));
        let result = |cost: f64, error: bool| {
            json!({"type": "result", "subtype": "success", "is_error": error,
                   "total_cost_usd": cost, "modelUsage": {
                       "claude-small": model_usage(200_000),
                       "claude-big[1m]": model_usage(1_000_000)}})
        };
        agent.ingest(result(0.5, false));
        assert_eq!(agent.meters.context_window, Some(1_000_000));
        assert_eq!(agent.meters.total_tokens, Some(80));
        agent.ingest(result(0.75, false));
        let cost = |a: &AgentPane| a.meters.cost.as_ref().map(|c| c.micro_usd);
        assert_eq!(cost(&agent), Some(750_000), "the newest total, not a sum");
        agent.ingest(result(0.0, true));
        assert_eq!(cost(&agent), Some(750_000), "a crash result carries zeroes");

        agent.ingest(
            json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": format!("{}7", super::super::CONTEXT_REQUEST),
            "response": {"autoCompactThreshold": 900_000, "isAutoCompactEnabled": true}}}),
        );
        assert_eq!(agent.meters.compact_at, Some(900_000));
        // An agent that doesn't know the request: nothing said, nothing shown.
        let events = agent.ingest(json!({"type": "control_response", "response": {
            "subtype": "error", "error": "unknown request",
            "request_id": format!("{}8", super::super::CONTEXT_REQUEST)}}));
        assert!(events.is_empty(), "{events:?}");
        agent.ingest(
            json!({"type": "control_response", "response": {"subtype": "success",
            "request_id": format!("{}9", super::super::CONTEXT_REQUEST),
            "response": {"autoCompactThreshold": 900_000, "isAutoCompactEnabled": false}}}),
        );
        assert_eq!(agent.meters.compact_at, None, "auto-compaction is off");

        // Another model: the old window says nothing about it.
        agent.ingest(assistant("claude-other", 500));
        assert_eq!(agent.meters.context_tokens, Some(602));
        assert_eq!(agent.meters.context_window, None);
    }

    fn turn(h: &mut Harness, pane: PaneId, prompt: &str) {
        let before = h.kinds(pane).iter().filter(|k| *k == "turn_end").count();
        h.server.agent_prompt(pane, prompt).unwrap();
        h.pump(prompt, |s| {
            let agent = s.panes[&pane].agent.as_deref().unwrap();
            !agent.busy
                && agent
                    .in_memory(0, 10_000)
                    .unwrap()
                    .iter()
                    .filter(|(_, e)| e.contains(r#""kind":"turn_end""#))
                    .count()
                    > before
        });
    }

    fn meters(h: &Harness, pane: PaneId) -> AgentMeters {
        h.server.panes[&pane].meta().agent.unwrap().meters
    }

    fn compactions(h: &Harness, pane: PaneId) -> Vec<Value> {
        h.events(pane)
            .into_iter()
            .filter(|e| e["kind"] == "compaction")
            .collect()
    }

    #[test]
    fn claude_meters_and_compaction_survive_a_restart() {
        let mut h = Harness::with_store("meters-claude");
        let pane = h.new_agent();
        turn(&mut h, pane, "meter 150000");
        h.pump("context report", |s| {
            let agent = s.panes[&pane].agent.as_deref().unwrap();
            agent.meters.compact_at.is_some()
        });
        let m = meters(&h, pane);
        assert_eq!(m.context_tokens, Some(150_000));
        assert_eq!(m.context_window, Some(200_000));
        assert_eq!(m.compact_at, Some(167_000));
        assert_eq!(m.total_tokens, Some(150_000 + 50 + 1_054));
        let cost = m.cost.unwrap();
        assert_eq!(
            (cost.micro_usd, cost.provider.as_str()),
            (250_000, "claude")
        );
        assert!(m.turn_started_ms.is_none() && m.last_turn_ms.is_some());
        let log = std::fs::read_to_string(h.dir.join("fake.log")).unwrap();
        assert!(log.contains(r#""detail": "summary""#), "{log}");

        turn(&mut h, pane, "compact");
        let events = compactions(&h, pane);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["trigger"], "auto");
        assert_eq!(events[0]["pre_tokens"], 168_000);
        assert_eq!(events[0]["post_tokens"], 31_000);
        assert_eq!(events[0]["context_window"], 200_000);
        let m = meters(&h, pane);
        assert_eq!(m.context_tokens, Some(31_000), "the meter dropped");
        let compaction = m.compaction.clone().unwrap();
        assert_eq!(Some(compaction.event), events[0]["id"].as_u64());
        assert_eq!(compaction.count, 1);
        assert!(
            h.server.panes[&pane]
                .screen_text(20)
                .contains("context compacted automatically: 168000 -> 31000 tokens")
        );

        let h = h.restart();
        let (&pane, _) = h.server.panes.iter().next().expect("agent pane restored");
        assert_eq!(meters(&h, pane), m);
        assert_eq!(compactions(&h, pane), events);
    }

    #[test]
    fn a_turn_cut_off_by_a_restart_stops_counting() {
        let mut h = Harness::with_store("meters-cut");
        let pane = h.new_agent();
        h.server.agent_prompt(pane, "hang").unwrap();
        h.pump("permission", |s| {
            !s.panes[&pane].agent.as_deref().unwrap().pending.is_empty()
        });
        let started = meters(&h, pane).turn_started_ms.expect("a turn runs");
        let asked = h.events(pane).last().unwrap()["ts"].as_u64().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(60));
        let h = h.restart();
        let (&pane, _) = h.server.panes.iter().next().expect("agent pane restored");
        let m = meters(&h, pane);
        assert_eq!(m.turn_started_ms, None);
        assert_eq!(m.run_ms, asked - started, "up to its last event");
        assert_eq!(m.last_turn_ms, Some(m.run_ms));
    }

    #[test]
    fn codex_meters_follow_its_token_usage_and_compaction() {
        let mut h = Harness::with_store("meters-codex");
        let pane = h.new_codex(Some("meter 120000"));
        h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
        let m = meters(&h, pane);
        assert_eq!(m.context_tokens, Some(120_000));
        assert_eq!(m.context_window, Some(200_000));
        assert_eq!(m.total_tokens, Some(120_000));
        assert_eq!(m.compact_at, Some(150_000), "the configured limit");
        assert_eq!(m.cost, None, "Codex reports no cost");

        turn(&mut h, pane, "compact");
        let events = compactions(&h, pane);
        assert_eq!(
            events.len(),
            1,
            "the deprecated notification is not a second"
        );
        assert_eq!(events[0]["pre_tokens"], 120_000);
        assert_eq!(events[0]["post_tokens"], 31_000);
        assert!(events[0]["trigger"].is_null(), "Codex doesn't say");
        assert_eq!(meters(&h, pane).context_tokens, Some(31_000));

        turn(&mut h, pane, "compact-quiet");
        let events = compactions(&h, pane);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["pre_tokens"], 31_000);
        assert!(events[1]["post_tokens"].is_null());
        let m = meters(&h, pane);
        assert_eq!(m.context_tokens, None, "unknown until reported again");
        assert_eq!(m.compaction.as_ref().unwrap().count, 2);

        let h = h.restart();
        let (&pane, _) = h.server.panes.iter().next().expect("agent pane restored");
        assert_eq!(meters(&h, pane), m);
    }

    #[test]
    fn a_handoff_keeps_run_time_and_cost_but_not_the_context() {
        let mut h = Harness::with_store("meters-handoff");
        // Only the fake presets, so the handoff never finds a real `codex`.
        h.server
            .cfg
            .presets
            .retain(|p| p.agent.is_none() || p.name.starts_with("fake"));
        let pane = h.new_agent();
        turn(&mut h, pane, "meter 150000");
        turn(&mut h, pane, "compact");
        let before = meters(&h, pane);
        h.server
            .command(
                0,
                crate::proto::Command::AgentHandoff {
                    pane,
                    provider: "codex".into(),
                },
            )
            .unwrap();
        assert!(
            meters(&h, pane).turn_started_ms.is_some(),
            "the transcript runs"
        );
        h.pump("codex reply", |s| s.panes[&pane].state == AgentState::Done);
        let m = meters(&h, pane);
        assert_eq!(m.cost, before.cost, "still labelled as Claude's");
        assert!(m.run_ms >= before.run_ms);
        assert_eq!(
            (m.context_tokens, m.context_window, m.total_tokens),
            (None, None, None)
        );
        assert!(m.compaction.is_none() && m.turn_started_ms.is_none());
    }

    #[test]
    fn a_flood_of_usage_lines_goes_out_once_a_second() {
        let mut h = Harness::with_store("meters-flood");
        let pane = h.new_agent();
        turn(&mut h, pane, "meter 150000");
        let generation = h.server.panes[&pane].agent.as_deref().unwrap().generation;
        let line = |read: u64| super::super::Line::Json(assistant("fake-model", read));
        // The first line starts a turn: that is news, published at once.
        h.server.agent_line(pane, generation, line(10));
        let rev = h.server.rev;
        for read in 0..2_000 {
            h.server.agent_line(pane, generation, line(read));
        }
        let agent = h.server.panes[&pane].agent.as_deref().unwrap();
        assert_eq!(agent.meters.context_tokens, Some(2_000 - 1 + 102));
        assert_ne!(agent.meters, agent.saved_meters, "not written per line");
        assert_eq!(h.server.rev, rev, "no state broadcast per line");

        h.server.last_info = std::time::Instant::now() - std::time::Duration::from_secs(2);
        h.server.tick();
        let agent = h.server.panes[&pane].agent.as_deref().unwrap();
        assert_eq!(agent.meters, agent.saved_meters, "saved with the refresh");
        assert_eq!(h.server.rev, rev + 1, "published with the refresh");
        assert!(!h.server.meters_dirty);
    }

    #[test]
    fn provider_numbers_stay_in_range() {
        let mut agent = claude();
        agent.ingest(assistant("claude-big", 1_000));
        let huge = json!({"inputTokens": MAX_TOKENS, "outputTokens": MAX_TOKENS,
            "cacheReadInputTokens": MAX_TOKENS, "cacheCreationInputTokens": MAX_TOKENS,
            "contextWindow": 1_000});
        agent.ingest(
            json!({"type": "result", "subtype": "success", "is_error": false,
            "total_cost_usd": 1e300, "modelUsage": {"claude-big": huge}}),
        );
        assert_eq!(agent.meters.total_tokens, Some(MAX_TOKENS), "capped sum");
        assert_eq!(agent.meters.cost, None, "an absurd cost is dropped");

        // A compaction point beyond the window says nothing.
        let mut m = AgentMeters {
            context_window: Some(1_000),
            compact_at: Some(5_000),
            ..AgentMeters::default()
        };
        m.sanitize();
        assert_eq!(m.compact_at, None);
        m.compact_at = Some(900);
        m.sanitize();
        assert_eq!(m.compact_at, Some(900));
    }

    #[test]
    fn run_time_adds_up_finished_turns() {
        let mut m = AgentMeters::default();
        assert!(m.is_empty());
        m.end_turn(50);
        assert!(m.is_empty(), "no turn was running");
        m.begin_turn(1_000);
        m.begin_turn(1_500);
        m.end_turn(3_000);
        m.begin_turn(10_000);
        m.end_turn(10_500);
        assert_eq!((m.run_ms, m.last_turn_ms), (2_500, Some(500)));
        // A clock that went backwards adds nothing.
        m.begin_turn(20_000);
        m.end_turn(19_000);
        assert_eq!((m.run_ms, m.last_turn_ms), (2_500, Some(0)));
    }

    #[test]
    fn a_new_session_keeps_run_time_and_cost_only() {
        let mut m = AgentMeters {
            context_tokens: Some(10),
            context_window: Some(100),
            compact_at: Some(80),
            total_tokens: Some(30),
            run_ms: 7,
            ..AgentMeters::default()
        };
        m.set_cost(0.25, "claude");
        m.set_cost(f64::NAN, "claude");
        m.set_cost(-1.0, "claude");
        m.compacted(Some("auto"), Some(90), None);
        assert_eq!(m.context_tokens, None, "unknown until reported again");
        m.new_session();
        assert_eq!(m.run_ms, 7);
        assert_eq!(m.cost.as_ref().unwrap().micro_usd, 250_000);
        assert_eq!(
            (
                m.context_tokens,
                m.context_window,
                m.compact_at,
                m.total_tokens
            ),
            (None, None, None, None)
        );
        assert!(m.compaction.is_none());
        assert_eq!(tokens(&json!(u64::MAX)), None);
        assert_eq!(tokens(&json!(-3)), None);
        assert_eq!(tokens(&json!(12)), Some(12));
    }
}
