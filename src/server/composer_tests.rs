//! Slash commands and `@file` in the composer (#82): the agent's commands
//! with their descriptions, `/compact` reaching Claude as typed, file search
//! in the agent's folder, and neither from inside a pane.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::ServerEvent;
use super::agent_panes::tests::Harness;
use super::remote::access;
use super::worktree::{self, Reply};
use crate::auth::Scope;
use crate::proto::{ClientMsg, Command, Request};

fn init(h: &mut Harness, pane: u32) {
    h.pump("commands", |s| {
        s.panes[&pane]
            .agent
            .as_ref()
            .is_some_and(|a| a.session_id.is_some() && !a.commands.is_empty())
    });
}

/// Answer `req` the way an attached client's request is, running the
/// worker-thread step if it has one.
fn answer(h: &mut Harness, req: Request) -> Value {
    let (tx, rx) = mpsc::channel();
    h.server.answer(req, Reply::Test(tx));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(outcome) = rx.try_recv() {
            return outcome.unwrap_or_else(|r| serde_json::json!({"ok": false, "error": r.error}));
        }
        assert!(Instant::now() < deadline, "no answer");
        if let Ok(ServerEvent::Worktree(job)) = h.rx.recv_timeout(Duration::from_millis(20)) {
            h.server.worktree_done(*job);
        }
    }
}

#[test]
fn the_agents_commands_are_listed_with_descriptions() {
    let mut h = Harness::new("composer-commands");
    h.attach(8);
    let pane = h.new_agent();
    init(&mut h, pane);
    let v = answer(&mut h, Request::AgentCommands { pane });
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["provider"], "claude");
    let commands = v["commands"].as_array().unwrap();
    let names: Vec<_> = commands
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["compact", "review", "context"]);
    assert!(
        commands[0]["description"]
            .as_str()
            .unwrap()
            .starts_with("Clear conversation history")
    );
    assert!(
        commands[0]["hint"]
            .as_str()
            .unwrap()
            .contains("summarization")
    );
    // Known by name only: no description, no hint key.
    assert!(commands[2].get("description").is_none());

    let missing = 9999;
    let v = answer(&mut h, Request::AgentCommands { pane: missing });
    assert_eq!(v["ok"], false, "{v}");
}

#[test]
fn slash_compact_reaches_claude_as_typed() {
    let mut h = Harness::new("composer-compact");
    h.attach(8);
    let pane = h.new_agent();
    init(&mut h, pane);
    h.server
        .command(
            8,
            Command::AgentPrompt {
                pane,
                text: "/compact keep the API notes".into(),
            },
        )
        .unwrap();
    h.pump("compacted", |s| {
        let agent = s.panes[&pane].agent.as_ref().unwrap();
        !agent.busy && agent.meters.compaction.is_some()
    });
    let marks: Vec<Value> = h
        .events(pane)
        .into_iter()
        .filter(|e| e["kind"] == "compaction")
        .collect();
    assert_eq!(marks.len(), 1, "{:?}", h.kinds(pane));
    assert_eq!(marks[0]["trigger"], "manual");
}

#[test]
fn files_are_searched_in_the_agents_folder() {
    let _serial = super::composer::SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut h = Harness::new("composer-files");
    std::fs::create_dir_all(h.dir.join("src")).unwrap();
    std::fs::write(h.dir.join("src/x.rs"), "fn main() {}").unwrap();
    h.attach(8);
    let pane = h.new_agent();
    init(&mut h, pane);
    let v = answer(
        &mut h,
        Request::AgentFiles {
            pane,
            query: "src/x".into(),
        },
    );
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["files"], serde_json::json!(["src/x.rs"]));

    let long = answer(
        &mut h,
        Request::AgentFiles {
            pane,
            query: "x".repeat(super::composer::MAX_QUERY + 1),
        },
    );
    assert_eq!(long["ok"], false, "{long}");
    let shell = answer(
        &mut h,
        Request::AgentFiles {
            pane: 9999,
            query: String::new(),
        },
    );
    assert_eq!(shell["ok"], false, "{shell}");
}

#[test]
fn panes_and_view_devices_cannot_ask() {
    for req in [
        Request::AgentCommands { pane: 1 },
        Request::AgentFiles {
            pane: 1,
            query: String::new(),
        },
    ] {
        assert!(req.refused_in_pane(), "{req:?}");
        assert!(worktree::in_pane_error(&req).contains("pane"));
        let message = ClientMsg::Request { id: 1, req };
        assert!(Scope::View.check(access(&message)).is_err());
        assert!(Scope::Full.check(access(&message)).is_ok());
    }
}
