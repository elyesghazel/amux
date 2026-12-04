//! The prompt queue (#80): queued prompts run in order, one per turn, a
//! steered one joins the running turn, and the queue survives a restart.

use serde_json::Value;

use super::agent_panes::tests::Harness;
use super::remote::access;
use crate::auth::Scope;
use crate::layout::PaneId;
use crate::proto::{AgentState, ClientMsg, Command, QueueAction};

fn queue(pane: PaneId, action: QueueAction, id: Option<u64>, text: Option<&str>) -> Command {
    Command::AgentQueue {
        pane,
        action,
        item: id,
        text: text.map(String::from),
        to: None,
    }
}

fn add(h: &mut Harness, pane: PaneId, text: &str) {
    h.server
        .command(0, queue(pane, QueueAction::Add, None, Some(text)))
        .unwrap();
}

fn queued(h: &Harness, pane: PaneId) -> Vec<(u64, String)> {
    h.server.panes[&pane]
        .agent
        .as_ref()
        .unwrap()
        .queue
        .iter()
        .map(|q| (q.id, q.text.clone()))
        .collect()
}

fn texts(h: &Harness, pane: PaneId, kind: &str) -> Vec<String> {
    h.events(pane)
        .iter()
        .filter(|e| e["kind"] == kind)
        .map(|e| e["text"].as_str().unwrap().to_string())
        .collect()
}

fn log(h: &Harness, key: &str) -> Vec<Value> {
    std::fs::read_to_string(h.dir.join("fake.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v.get(key).cloned())
        .collect()
}

fn ready(h: &mut Harness, pane: PaneId) {
    h.pump("init", |s| {
        s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
    });
}

fn idle_with_empty_queue(s: &super::Server, pane: PaneId) -> bool {
    let a = s.panes[&pane].agent.as_ref().unwrap();
    !a.busy && a.queue.is_empty()
}

#[test]
fn three_queued_prompts_run_in_order_after_the_turn() {
    let mut h = Harness::new("queue-order");
    let pane = h.new_agent();
    ready(&mut h, pane);
    h.server.agent_prompt(pane, "hold").unwrap();
    for text in ["one", "two", "three"] {
        add(&mut h, pane, text);
    }
    // Nothing went out while the turn runs.
    assert_eq!(queued(&h, pane).len(), 3);
    assert_eq!(texts(&h, pane, "user"), ["hold"]);
    let meta = h.server.panes[&pane].meta().agent.unwrap();
    assert_eq!(meta.queue.len(), 3);

    // Move "three" to the front, edit "one", remove "two".
    let (one, two, three) = {
        let q = queued(&h, pane);
        (q[0].0, q[1].0, q[2].0)
    };
    h.server
        .command(
            0,
            Command::AgentQueue {
                pane,
                action: QueueAction::Move,
                item: Some(three),
                text: None,
                to: Some(0),
            },
        )
        .unwrap();
    h.server
        .command(0, queue(pane, QueueAction::Edit, Some(one), Some("first")))
        .unwrap();
    h.server
        .command(0, queue(pane, QueueAction::Remove, Some(two), None))
        .unwrap();
    add(&mut h, pane, "last");
    assert_eq!(
        queued(&h, pane)
            .into_iter()
            .map(|(_, t)| t)
            .collect::<Vec<_>>(),
        ["three", "first", "last"]
    );

    // The held turn ends with a steered message; then one prompt per turn.
    let steer = queued(&h, pane)[0].0;
    h.server
        .command(0, queue(pane, QueueAction::Send, Some(steer), None))
        .unwrap();
    h.pump("queue drained", |s| {
        idle_with_empty_queue(s, pane) && s.panes[&pane].state == AgentState::Done
    });
    assert_eq!(log(&h, "prompt"), ["hold", "three", "first", "last"]);
    assert_eq!(
        texts(&h, pane, "text"),
        ["steered: three", "echo: first", "echo: last"]
    );
    let steered: Vec<Value> = h
        .events(pane)
        .into_iter()
        .filter(|e| e["kind"] == "user" && e["steer"] == true)
        .collect();
    assert_eq!(steered.len(), 1);
    assert_eq!(steered[0]["text"], "three");
}

#[test]
fn a_prompt_added_to_an_idle_agent_goes_out_at_once() {
    let mut h = Harness::new("queue-idle");
    let pane = h.new_agent();
    ready(&mut h, pane);
    add(&mut h, pane, "now");
    assert!(queued(&h, pane).is_empty());
    h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
    assert_eq!(texts(&h, pane, "text"), ["echo: now"]);
}

#[test]
fn the_queue_survives_a_daemon_restart() {
    let mut h = Harness::with_store("queue-restart");
    let pane = h.new_agent();
    ready(&mut h, pane);
    h.server.agent_prompt(pane, "hold").unwrap();
    add(&mut h, pane, "after restart");
    add(&mut h, pane, "and then");

    let mut h = h.restart();
    let (&pane, _) = h.server.panes.iter().next().expect("agent pane restored");
    let q = queued(&h, pane);
    assert_eq!(
        q.iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(),
        ["after restart", "and then"]
    );
    let restored_max = q.iter().map(|(id, _)| *id).max().unwrap();
    assert!(
        h.server.panes[&pane].agent.as_ref().unwrap().next_queued > restored_max,
        "new ids never reuse a restored one"
    );
    // The restored agent waits, idle, until the user acts: adding (or
    // sending) one starts the queue from its head, in order.
    assert_eq!(queued(&h, pane).len(), 2);
    add(&mut h, pane, "third");
    h.pump("queue drained", |s| {
        idle_with_empty_queue(s, pane) && s.panes[&pane].state == AgentState::Done
    });
    let replies = texts(&h, pane, "text");
    assert_eq!(
        replies[replies.len() - 3..],
        ["echo: after restart", "echo: and then", "echo: third"]
    );
}

#[test]
fn codex_takes_a_steered_message_into_the_running_turn() {
    let mut h = Harness::new("queue-codex-steer");
    let pane = h.new_codex(Some("hold"));
    h.pump("turn id", |s| {
        s.panes[&pane].agent.as_ref().unwrap().busy && codex_turn_known(s, pane)
    });
    add(&mut h, pane, "look at the tests too");
    let id = queued(&h, pane)[0].0;
    h.server
        .command(0, queue(pane, QueueAction::Send, Some(id), None))
        .unwrap();
    h.pump("steered", |s| s.panes[&pane].state == AgentState::Done);
    let steer = log(&h, "steer");
    assert_eq!(steer, ["look at the tests too"]);
    assert_eq!(log(&h, "turn")[0], "turn_1");
    assert_eq!(
        texts(&h, pane, "text").last().unwrap(),
        "steered: look at the tests too"
    );
    assert!(queued(&h, pane).is_empty());
}

fn codex_turn_known(s: &super::Server, pane: PaneId) -> bool {
    s.panes[&pane]
        .agent
        .as_ref()
        .unwrap()
        .codex_running_turn()
        .is_some()
}

#[test]
fn a_steer_the_provider_cannot_take_stays_queued() {
    let mut h = Harness::new("queue-steer-early");
    let pane = h.new_codex(None);
    // Not busy: a send is a plain prompt. Busy without a turn id: refused.
    h.server
        .panes
        .get_mut(&pane)
        .unwrap()
        .agent
        .as_mut()
        .unwrap()
        .busy = true;
    add(&mut h, pane, "wait");
    let id = queued(&h, pane)[0].0;
    let error = h
        .server
        .command(0, queue(pane, QueueAction::Send, Some(id), None))
        .unwrap_err();
    assert!(error.contains("not started yet"), "{error}");
    assert_eq!(queued(&h, pane).len(), 1);
}

#[test]
fn bad_queue_requests_are_refused() {
    let mut h = Harness::new("queue-bad");
    let pane = h.new_agent();
    ready(&mut h, pane);
    h.server.agent_prompt(pane, "hold").unwrap();
    let empty = h
        .server
        .command(0, queue(pane, QueueAction::Add, None, Some("  \n")))
        .unwrap_err();
    assert!(empty.contains("empty"), "{empty}");
    let long = "x".repeat(super::agent::MAX_PROMPT + 1);
    assert!(
        h.server
            .command(0, queue(pane, QueueAction::Add, None, Some(&long)))
            .is_err()
    );
    let missing = h
        .server
        .command(0, queue(pane, QueueAction::Remove, Some(99), None))
        .unwrap_err();
    assert!(missing.contains("no longer queued"), "{missing}");
    for i in 0..super::queue::MAX_QUEUE {
        add(&mut h, pane, &format!("p{i}"));
    }
    assert!(
        h.server
            .command(0, queue(pane, QueueAction::Add, None, Some("one more")))
            .is_err()
    );
}

#[test]
fn only_full_clients_outside_panes_change_the_queue() {
    let mut h = Harness::new("queue-scope");
    let pane = h.new_agent();
    ready(&mut h, pane);
    h.attach_as(7, true);
    let error = h
        .server
        .command(7, queue(pane, QueueAction::Add, None, Some("from a pane")))
        .unwrap_err();
    assert!(error.contains("inside a perch pane"), "{error}");
    assert!(queued(&h, pane).is_empty());

    let message = ClientMsg::Cmd {
        id: 1,
        command: queue(pane, QueueAction::Add, None, Some("x")),
    };
    assert!(Scope::View.check(access(&message)).is_err());
    assert!(Scope::Full.check(access(&message)).is_ok());
}

#[test]
fn stopping_a_turn_holds_the_queue_until_the_user_acts() {
    let mut h = Harness::new("queue-held");
    let pane = h.new_agent();
    ready(&mut h, pane);
    h.server.agent_prompt(pane, "hold").unwrap();
    add(&mut h, pane, "later");
    h.server.agent_interrupt(pane).unwrap();
    let meta = h.server.panes[&pane].meta().agent.unwrap();
    assert!(meta.queue_held);
    // The held turn ends (the fake ends it with the next message, a plain
    // prompt the user typed): the queue does not go on by itself.
    h.server.agent_prompt(pane, "typed").unwrap();
    h.pump("turn end", |s| !s.panes[&pane].agent.as_ref().unwrap().busy);
    assert_eq!(queued(&h, pane).len(), 1);
    assert_eq!(log(&h, "prompt"), ["hold", "typed"]);
    // Sending it releases the hold.
    let id = queued(&h, pane)[0].0;
    h.server
        .command(0, queue(pane, QueueAction::Send, Some(id), None))
        .unwrap();
    h.pump("sent", |s| {
        idle_with_empty_queue(s, pane) && s.panes[&pane].state == AgentState::Done
    });
    assert_eq!(log(&h, "prompt"), ["hold", "typed", "later"]);
    assert!(!h.server.panes[&pane].meta().agent.unwrap().queue_held);
}

#[test]
fn the_item_does_not_clash_with_the_request_id() {
    let json = r#"{"t":"cmd","id":3,"op":"agent_queue","pane":1,"action":"move","item":7,"to":1}"#;
    let message: ClientMsg = serde_json::from_str(json).unwrap();
    let ClientMsg::Cmd {
        id,
        command: Command::AgentQueue { item, to, .. },
    } = message
    else {
        panic!("not a queue command");
    };
    assert_eq!((id, item, to), (3, Some(7), Some(1)));
}

#[test]
fn a_failing_turn_holds_the_queue() {
    let mut h = Harness::new("queue-error");
    let pane = h.new_agent();
    ready(&mut h, pane);
    h.server.agent_prompt(pane, "hold").unwrap();
    add(&mut h, pane, "fail");
    add(&mut h, pane, "next");
    let id = queued(&h, pane)[0].0;
    h.server
        .command(0, queue(pane, QueueAction::Send, Some(id), None))
        .unwrap();
    h.pump("failed turn", |s| {
        !s.panes[&pane].agent.as_ref().unwrap().busy
    });
    let meta = h.server.panes[&pane].meta().agent.unwrap();
    assert!(meta.queue_held);
    assert_eq!(meta.queue.len(), 1);
    assert_eq!(texts(&h, pane, "user"), ["hold", "fail"]);
}

#[test]
fn a_steer_codex_refuses_goes_back_to_the_queue() {
    let mut h = Harness::new("queue-codex-refused");
    let pane = h.new_codex(Some("hold"));
    h.pump("turn id", |s| {
        s.panes[&pane].agent.as_ref().unwrap().busy && codex_turn_known(s, pane)
    });
    add(&mut h, pane, "refuse this");
    let id = queued(&h, pane)[0].0;
    h.server
        .command(0, queue(pane, QueueAction::Send, Some(id), None))
        .unwrap();
    assert!(queued(&h, pane).is_empty());
    h.pump("back in the queue", |s| {
        !s.panes[&pane].agent.as_ref().unwrap().queue.is_empty()
    });
    assert_eq!(queued(&h, pane), [(id, "refuse this".to_string())]);
    assert!(
        h.events(pane)
            .iter()
            .any(|e| e["kind"] == "notice" && e["text"].as_str().unwrap().contains("queued again"))
    );
}

#[test]
fn the_queue_caps_its_total_text() {
    let mut h = Harness::new("queue-bytes");
    let pane = h.new_agent();
    ready(&mut h, pane);
    h.server.agent_prompt(pane, "hold").unwrap();
    let big = "x".repeat(60 << 10);
    add(&mut h, pane, &big);
    add(&mut h, pane, &big);
    let error = h
        .server
        .command(0, queue(pane, QueueAction::Add, None, Some(&big)))
        .unwrap_err();
    assert!(error.contains("KiB"), "{error}");
    let id = queued(&h, pane)[0].0;
    let grown = "y".repeat(70 << 10);
    assert!(
        h.server
            .command(0, queue(pane, QueueAction::Edit, Some(id), Some(&grown)))
            .is_err()
    );
}

#[test]
fn a_restored_queue_drops_bad_items_and_never_reuses_ids() {
    let spec = super::agent::AgentSpec {
        provider: "claude".into(),
        program: vec!["claude".into()],
        cwd: None,
        env: Vec::new(),
        model: None,
        effort: None,
        permission_mode: "default".into(),
        chosen_mode: false,
        project_settings: false,
    };
    let mut agent = super::agent::AgentPane::new("a".into(), spec);
    let json = r#"[{"id":3,"text":"ok"},{"id":"x"},{"id":3,"text":"dup"},{"id":4,"text":"  "},{"id":5,"text":"fine"}]"#;
    super::queue::restore(&mut agent, Some(json), 1_000);
    let restored: Vec<(u64, &str)> = agent
        .queue
        .iter()
        .map(|q| (q.id, q.text.as_str()))
        .collect();
    assert_eq!(restored, [(3, "ok"), (5, "fine")]);
    assert_eq!(agent.next_queued, 1_000);
    super::queue::restore(&mut agent, Some("not json"), 1);
    assert!(agent.queue.is_empty());
}
