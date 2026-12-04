//! The agent's todo list (#46, `proto::AgentPlan`), read from what the
//! provider itself sends: Claude's `TodoWrite` tool call (input
//! `{todos:[{content, status, activeForm}]}`) and Codex's `turn/plan/updated`
//! notification (`{explanation?, plan:[{step, status}]}`, status
//! `pending|inProgress|completed`). The newest list replaces the last; an
//! empty one clears it.

use serde_json::Value;

use super::clip;
use crate::proto::{AgentPlan, AgentPlanItem, AgentPlanStatus};

/// Items kept per plan; the rest are dropped.
pub const MAX_ITEMS: usize = 100;
/// Bytes kept per item text.
pub const MAX_ITEM_TEXT: usize = 500;
/// Bytes kept of Codex's explanation.
pub const MAX_EXPLANATION: usize = 2000;

fn status(value: &Value) -> Option<AgentPlanStatus> {
    match value.as_str()? {
        "pending" => Some(AgentPlanStatus::Pending),
        "in_progress" | "inProgress" => Some(AgentPlanStatus::InProgress),
        "completed" => Some(AgentPlanStatus::Completed),
        _ => None,
    }
}

fn text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| clip(text, MAX_ITEM_TEXT))
}

/// The plan from a list of items, `None` when the list says nothing (not a
/// list): the old plan stays. An empty list is an empty plan.
fn plan(
    list: &Value,
    item: impl Fn(&Value) -> Option<AgentPlanItem>,
    provider: &str,
    now: u64,
) -> Option<AgentPlan> {
    let items = list
        .as_array()?
        .iter()
        .filter_map(item)
        .take(MAX_ITEMS)
        .collect();
    Some(AgentPlan {
        items,
        explanation: None,
        provider: provider.into(),
        updated_ms: now,
    })
}

/// Claude's `TodoWrite` input.
pub fn from_claude(input: &Value, now: u64) -> Option<AgentPlan> {
    plan(
        &input["todos"],
        |todo| {
            Some(AgentPlanItem {
                text: text(&todo["content"])?,
                active: text(&todo["activeForm"]),
                status: status(&todo["status"])?,
            })
        },
        "claude",
        now,
    )
}

/// Codex's `turn/plan/updated` params.
pub fn from_codex(params: &Value, now: u64) -> Option<AgentPlan> {
    let mut plan = plan(
        &params["plan"],
        |step| {
            Some(AgentPlanItem {
                text: text(&step["step"])?,
                active: None,
                status: status(&step["status"])?,
            })
        },
        "codex",
        now,
    )?;
    plan.explanation = params["explanation"]
        .as_str()
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| clip(e, MAX_EXPLANATION));
    Some(plan)
}

/// What is stored and shown: an empty plan is no plan.
pub fn keep(plan: AgentPlan) -> Option<AgentPlan> {
    (!plan.items.is_empty()).then_some(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::PaneId;
    use crate::proto::AgentState;
    use crate::server::agent_panes::tests::Harness;
    use serde_json::json;

    fn turn(h: &mut Harness, pane: PaneId, prompt: &str) {
        let ends = |h: &Harness| h.kinds(pane).iter().filter(|k| *k == "turn_end").count();
        let before = ends(h);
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

    fn shown(h: &Harness, pane: PaneId) -> Option<AgentPlan> {
        h.server.panes[&pane].agent.as_deref().unwrap().meta().plan
    }

    #[test]
    fn a_claude_agents_todo_list_is_its_plan_and_survives_a_restart() {
        let mut h = Harness::with_store("plan-claude");
        let pane = h.new_agent();
        turn(&mut h, pane, "plan 3");
        let plan = shown(&h, pane).expect("the plan is shown");
        let texts: Vec<_> = plan.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["Step 1", "Step 2", "Step 3"], "not the sub-agent's");
        assert_eq!(plan.items[1].status, AgentPlanStatus::InProgress);
        assert_eq!(plan.items[1].active.as_deref(), Some("Doing step 2"));
        // The tool call still shows in the transcript.
        assert!(h.kinds(pane).iter().any(|k| k == "tool_use"));

        h.server.last_info = std::time::Instant::now() - std::time::Duration::from_secs(2);
        h.server.tick();
        let mut h = h.restart();
        let (&pane, _) = h.server.panes.iter().next().expect("agent pane restored");
        assert_eq!(shown(&h, pane), Some(plan));

        turn(&mut h, pane, "plan 0");
        assert_eq!(shown(&h, pane), None, "an empty list clears it");
        h.server.last_info = std::time::Instant::now() - std::time::Duration::from_secs(2);
        h.server.tick();
        let h = h.restart();
        let (&pane, _) = h.server.panes.iter().next().expect("agent pane restored");
        assert_eq!(shown(&h, pane), None, "cleared in the store too");
    }

    #[test]
    fn a_codex_agents_plan_update_is_its_plan() {
        let mut h = Harness::with_store("plan-codex");
        let pane = h.new_codex(Some("plan 2"));
        h.pump("planned", |s| s.panes[&pane].state == AgentState::Done);
        let plan = shown(&h, pane).expect("the plan is shown");
        assert_eq!(plan.items.len(), 2);
        assert_eq!(plan.items[0].status, AgentPlanStatus::Completed);
        assert_eq!(plan.items[1].status, AgentPlanStatus::InProgress);
        assert_eq!(plan.explanation.as_deref(), Some("Fake plan"));
        assert_eq!(plan.provider, "codex");
    }

    #[test]
    fn claude_todos_become_the_plan() {
        let plan = from_claude(
            &json!({"todos": [
                {"content": "Read the code", "status": "completed", "activeForm": "Reading the code"},
                {"content": "Write tests", "status": "in_progress", "activeForm": "Writing tests"},
                {"content": "  ", "status": "pending"},
                {"content": "Ship", "status": "bogus"},
                {"content": "Merge", "status": "pending"},
            ]}),
            7,
        )
        .unwrap();
        let texts: Vec<_> = plan.items.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["Read the code", "Write tests", "Merge"]);
        assert_eq!(plan.items[1].status, AgentPlanStatus::InProgress);
        assert_eq!(plan.items[1].active.as_deref(), Some("Writing tests"));
        assert_eq!(plan.provider, "claude");
        assert_eq!(plan.updated_ms, 7);
        assert!(from_claude(&json!({"todos": "x"}), 0).is_none());
        assert!(keep(from_claude(&json!({"todos": []}), 0).unwrap()).is_none());
    }

    #[test]
    fn codex_steps_become_the_plan() {
        let plan = from_codex(
            &json!({"explanation": " Found the bug ", "plan": [
                {"step": "Reproduce", "status": "completed"},
                {"step": "Fix", "status": "inProgress"},
                {"step": "Test", "status": "pending"},
            ]}),
            1,
        )
        .unwrap();
        assert_eq!(plan.items.len(), 3);
        assert_eq!(plan.items[1].status, AgentPlanStatus::InProgress);
        assert_eq!(plan.explanation.as_deref(), Some("Found the bug"));
        assert_eq!(plan.provider, "codex");
    }

    #[test]
    fn plans_are_bounded() {
        let long = "x".repeat(10_000);
        let todos: Vec<_> = (0..500)
            .map(|_| json!({"content": long, "status": "pending", "activeForm": long}))
            .collect();
        let plan = from_claude(&json!({ "todos": todos }), 0).unwrap();
        assert_eq!(plan.items.len(), MAX_ITEMS);
        assert!(plan.items[0].text.len() <= MAX_ITEM_TEXT + 40);
        assert!(plan.items[0].active.as_ref().unwrap().len() <= MAX_ITEM_TEXT + 40);
        let plan = from_codex(&json!({"explanation": long, "plan": []}), 0).unwrap();
        assert!(plan.explanation.unwrap().len() <= MAX_EXPLANATION + 40);
    }
}
