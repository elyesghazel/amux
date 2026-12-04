//! Model and reasoning effort per thread (#77): both reach Claude's argv and
//! Codex's turns, a switch takes effect on the next turn, and only a client
//! outside every pane with full scope may switch.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::agent_panes::tests::Harness;
use super::remote::access;
use crate::auth::Scope;
use crate::proto::{AgentDecision, AgentState, Area, ClientMsg, Command};

fn log(h: &Harness, key: &str) -> Vec<Value> {
    std::fs::read_to_string(h.dir.join("fake.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get(key).is_some())
        .collect()
}

fn argvs(h: &Harness) -> Vec<Vec<String>> {
    log(h, "argv")
        .into_iter()
        .map(|v| serde_json::from_value(v["argv"].clone()).unwrap())
        .collect()
}

fn wait_argvs(h: &Harness, n: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while argvs(h).len() < n {
        assert!(Instant::now() < deadline, "no start number {n}");
        std::thread::sleep(Duration::from_millis(20));
    }
    argvs(h).pop().unwrap()
}

fn flag(argv: &[String], flag: &str) -> Option<String> {
    let i = argv.iter().position(|a| a == flag)?;
    argv.get(i + 1).cloned()
}

fn set_model(pane: u32, model: Option<&str>, effort: Option<&str>) -> Command {
    Command::AgentSetModel {
        pane,
        model: model.map(String::from),
        effort: effort.map(String::from),
    }
}

fn new_claude(h: &Harness, model: Option<&str>, effort: Option<&str>) -> Command {
    Command::NewAgent {
        provider: None,
        preset: Some("fake-agent".into()),
        cwd: Some(h.dir.clone()),
        cwd_from: None,
        model: model.map(String::from),
        effort: effort.map(String::from),
        prompt: None,
        area: Area {
            width: 80,
            height: 24,
        },
        permission_mode: None,
        confirm_bypass: false,
        continue_from: None,
        chat: None,
    }
}

fn session(h: &Harness, pane: u32) -> Option<String> {
    h.server.panes[&pane].agent.as_ref()?.session_id.clone()
}

#[test]
fn a_new_claude_agent_starts_with_the_picked_model_and_effort() {
    let mut h = Harness::new("model-new");
    h.attach(8);
    h.server
        .command(8, new_claude(&h, Some("opus"), Some("high")))
        .unwrap();
    let pane = *h.server.panes.keys().max().unwrap();
    h.pump("init", |s| {
        s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
    });
    let argv = wait_argvs(&h, 1);
    assert_eq!(flag(&argv, "--model").as_deref(), Some("opus"));
    assert_eq!(flag(&argv, "--effort").as_deref(), Some("high"));
    let meta = h.server.panes[&pane].agent.as_ref().unwrap().meta();
    assert_eq!(meta.effort.as_deref(), Some("high"));
    assert_eq!(meta.picked_model.as_deref(), Some("opus"));
}

#[test]
fn switching_an_idle_claude_agent_restarts_it_resuming_its_session() {
    let mut h = Harness::new("model-switch-idle");
    h.attach(8);
    let pane = h.new_agent();
    h.pump("init", |s| {
        s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
    });
    let first = wait_argvs(&h, 1);
    assert_eq!(flag(&first, "--effort"), None, "the default sends no flag");
    let session = session(&h, pane).unwrap();

    h.server
        .command(8, set_model(pane, Some("sonnet"), Some("max")))
        .unwrap();
    let argv = wait_argvs(&h, 2);
    assert_eq!(flag(&argv, "--model").as_deref(), Some("sonnet"));
    assert_eq!(flag(&argv, "--effort").as_deref(), Some("max"));
    assert!(argv.contains(&format!("--resume={session}")), "{argv:?}");
    let marks: Vec<Value> = h
        .events(pane)
        .into_iter()
        .filter(|e| e["kind"] == "model")
        .collect();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0]["to"], "sonnet");
    assert_eq!(marks[0]["effort"], "max");

    // The same choice again changes nothing.
    h.server
        .command(8, set_model(pane, Some("sonnet"), Some("max")))
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(argvs(&h).len(), 2);
}

#[test]
fn switching_a_busy_claude_agent_waits_for_the_turn_to_end() {
    let mut h = Harness::new("model-switch-busy");
    h.attach(8);
    let pane = h.new_agent();
    h.pump("init", |s| {
        s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
    });
    h.server.agent_prompt(pane, "touch mid.txt").unwrap();
    h.pump("permission", |s| {
        !s.panes[&pane].agent.as_ref().unwrap().pending.is_empty()
    });
    h.server
        .command(8, set_model(pane, Some("haiku"), Some("low")))
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(argvs(&h).len(), 1, "the turn is not cut short");
    let agent = h.server.panes[&pane].agent.as_ref().unwrap();
    let request = agent.pending[0].meta.request_id.clone();
    let generation = agent.generation;
    h.server
        .agent_answer(pane, &request, None, AgentDecision::Allow, None, None)
        .unwrap();
    h.pump("restart after the turn", |s| {
        s.panes[&pane].agent.as_ref().unwrap().generation > generation
    });
    let argv = wait_argvs(&h, 2);
    assert_eq!(flag(&argv, "--model").as_deref(), Some("haiku"));
    assert_eq!(flag(&argv, "--effort").as_deref(), Some("low"));
}

#[test]
fn codex_takes_the_model_and_effort_with_the_next_turn() {
    let mut h = Harness::new("model-codex");
    h.attach(8);
    let pane = h.new_codex(Some("hello"));
    h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
    h.server
        .command(8, set_model(pane, Some("gpt-5.5"), Some("xhigh")))
        .unwrap();
    h.server.agent_prompt(pane, "again").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let turn = loop {
        let turns: Vec<Value> = log(&h, "request")
            .into_iter()
            .filter(|v| v["request"] == "turn/start")
            .collect();
        if turns.len() >= 2 {
            break turns[1].clone();
        }
        assert!(Instant::now() < deadline, "no second turn");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(turn["params"]["model"], "gpt-5.5");
    assert_eq!(turn["params"]["effort"], "xhigh");
    assert_eq!(argvs(&h).len(), 1, "Codex is not restarted");
    assert!(log(&h, "schema_error").is_empty());
}

#[test]
fn unknown_efforts_and_odd_models_are_refused() {
    let mut h = Harness::new("model-refused");
    h.attach(8);
    let pane = h.new_agent();
    h.pump("init", |s| {
        s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
    });
    for (model, effort) in [
        (None, Some("minimal")),
        (None, Some("high --dangerously-skip-permissions")),
        (Some("--settings=x"), None),
        (Some("a b"), None),
        (Some("--dangerously-skip-permissions"), None),
        (Some("-x"), None),
    ] {
        assert!(h.server.command(8, set_model(pane, model, effort)).is_err());
    }
    assert!(
        h.server
            .command(8, new_claude(&h, None, Some("turbo")))
            .is_err()
    );
    let codex = h.new_codex(None);
    assert!(
        h.server
            .command(8, set_model(codex, None, Some("max")))
            .is_err()
    );
    std::thread::sleep(Duration::from_millis(200));
    let meta = h.server.panes[&pane].agent.as_ref().unwrap().meta();
    assert_eq!(meta.effort, None);
    assert_eq!(
        argvs(&h)
            .iter()
            .filter(|a| a.contains(&"-p".to_string()))
            .count(),
        1
    );
}

#[test]
fn panes_and_view_devices_cannot_switch_models() {
    let mut h = Harness::new("model-in-pane");
    let pane = h.new_agent();
    h.pump("init", |s| {
        s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
    });
    h.attach_as(7, true);
    let refused = h
        .server
        .command(7, set_model(pane, Some("opus"), Some("max")))
        .unwrap_err();
    assert!(refused.contains("inside a perch pane"), "{refused}");
    assert_eq!(
        h.server.panes[&pane].agent.as_ref().unwrap().meta().effort,
        None
    );

    let message = ClientMsg::Cmd {
        id: 1,
        command: set_model(1, Some("opus"), None),
    };
    assert!(Scope::View.check(access(&message)).is_err());
    assert!(Scope::Full.check(access(&message)).is_ok());
}
