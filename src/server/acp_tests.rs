//! ACP agent panes (#78), against the fake ACP agent in testdata: prompts
//! stream into the event store, permission requests become inbox items
//! answered with the agent's own options, file access stays in the folder,
//! sessions load again after a restart, and search, meters and handoff work.

use serde_json::{Value, json};

use super::PaneId;
use super::agent_panes::tests::Harness;
use crate::proto::{AgentDecision, AgentState, Command};

fn log(h: &Harness, key: &str) -> Vec<Value> {
    std::fs::read_to_string(h.dir.join("fake.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v.get(key).cloned())
        .collect()
}

fn requests(h: &Harness, method: &str) -> Vec<Value> {
    std::fs::read_to_string(h.dir.join("fake.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["request"] == method)
        .map(|v| v["params"].clone())
        .collect()
}

fn texts(h: &Harness, pane: PaneId) -> Vec<String> {
    h.events(pane)
        .into_iter()
        .filter(|e| e["kind"] == "text")
        .filter_map(|e| e["text"].as_str().map(String::from))
        .collect()
}

fn done(h: &mut Harness, pane: PaneId, what: &str) {
    h.pump(what, |s| s.panes[&pane].state == AgentState::Done);
}

fn ask(h: &mut Harness, pane: PaneId, what: &str) -> String {
    h.server.agent_prompt(pane, what).unwrap();
    h.pump("permission", |s| {
        !s.panes[&pane].agent.as_ref().unwrap().pending.is_empty()
    });
    h.server.panes[&pane].agent.as_ref().unwrap().pending[0]
        .meta
        .request_id
        .clone()
}

fn answers(h: &Harness) -> Vec<Value> {
    log(h, "answer")
        .into_iter()
        .filter_map(|a| a["result"]["outcome"].as_object().map(|o| json!(o)))
        .collect()
}

#[test]
fn an_acp_pane_starts_a_session_and_streams_a_turn() {
    let mut h = Harness::new("acp-prompt");
    let pane = h.new_acp(Some("hello"));
    done(&mut h, pane, "reply");
    assert_eq!(
        h.kinds(pane),
        ["user", "session", "reasoning", "text", "turn_end"]
    );
    assert_eq!(texts(&h, pane), ["echo: hello"]);
    let agent = h.server.panes[&pane].agent.as_deref().unwrap();
    assert_eq!(agent.meta().provider, "acp");
    assert_eq!(agent.model.as_deref(), Some("fake-acp-model"));
    assert!(agent.session_id.as_deref().unwrap().starts_with("ses_"));
    // Meters: tokens from the prompt's usage, run time measured by perch.
    assert_eq!(agent.meters.total_tokens, Some(42));
    assert!(agent.meters.last_turn_ms.is_some());

    assert!(log(&h, "schema_error").is_empty());
    assert_eq!(log(&h, "argv")[0], json!(["acp"]));
    let init = &requests(&h, "initialize")[0];
    assert_eq!(init["protocolVersion"], 1);
    assert_eq!(init["clientCapabilities"]["terminal"], false);
    assert_eq!(init["clientCapabilities"]["fs"]["writeTextFile"], true);
    let new = &requests(&h, "session/new")[0];
    assert_eq!(new["cwd"], h.dir.display().to_string());
    assert_eq!(new["mcpServers"], json!([]));
    // The agent offers perch's mode id, so it hears about it too.
    assert_eq!(requests(&h, "session/set_mode")[0]["modeId"], "default");

    // A plan update becomes the agent's plan (#46).
    h.server.agent_prompt(pane, "plan").unwrap();
    h.pump("plan", |s| {
        s.panes[&pane].agent.as_ref().unwrap().plan.is_some()
    });
    let plan = h.server.panes[&pane].agent.as_ref().unwrap().plan.clone();
    assert_eq!(plan.unwrap().items.len(), 2);
}

#[test]
fn acp_permissions_are_answered_with_the_agents_options() {
    let mut h = Harness::new("acp-approve");
    let pane = h.new_acp(None);
    let file = h.dir.join("ok.txt");

    // Allow: the "allow_once" option; the agent writes through perch.
    let request = ask(&mut h, pane, "write ok.txt");
    let pending = &h.server.panes[&pane].agent.as_ref().unwrap().pending[0];
    assert_eq!(pending.meta.tool_name, "edit");
    assert_eq!(pending.meta.tool_use_id.as_deref(), Some("call_1"));
    assert_eq!(
        pending.input["locations"][0],
        file.display().to_string().as_str()
    );
    assert_eq!(pending.input["diff"][0]["newText"], "hi\n");
    assert_eq!(pending.suggestions[0]["type"], "acpAllowAlways");
    h.server
        .agent_answer(pane, &request, None, AgentDecision::Allow, None, None)
        .unwrap();
    done(&mut h, pane, "written");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "hi\n");
    let again = h
        .server
        .agent_answer(pane, &request, None, AgentDecision::Deny, None, None)
        .unwrap_err();
    assert!(again.contains("not open"), "{again}");
    let events = h.events(pane);
    let result = events.iter().rfind(|e| e["kind"] == "tool_result").unwrap();
    assert_eq!(result["is_error"], false);

    // Deny: "reject_once"; the tool fails.
    let request = ask(&mut h, pane, "write no.txt");
    h.server
        .agent_answer(pane, &request, None, AgentDecision::Deny, None, None)
        .unwrap();
    done(&mut h, pane, "rejected");
    assert!(!h.dir.join("no.txt").exists());
    let events = h.events(pane);
    let result = events.iter().rfind(|e| e["kind"] == "tool_result").unwrap();
    assert_eq!(result["is_error"], true);

    // Always: "allow_always", the one suggestion.
    let request = ask(&mut h, pane, "write always.txt");
    h.server
        .agent_answer(pane, &request, None, AgentDecision::Always, Some(0), None)
        .unwrap();
    done(&mut h, pane, "always");
    assert!(h.dir.join("always.txt").exists());

    let picked: Vec<Value> = answers(&h)
        .into_iter()
        .map(|o| o["optionId"].clone())
        .collect();
    assert_eq!(picked, ["once", "reject", "always"]);
    assert!(log(&h, "schema_error").is_empty());
}

#[test]
fn accept_edits_allows_edits_in_the_folder_without_asking() {
    let mut h = Harness::new("acp-accept-edits");
    let pane = h.new_acp(None);
    h.pump("session", |s| {
        s.panes[&pane].agent.as_ref().unwrap().acp_ready()
    });
    h.server.agent_set_mode(pane, "acceptEdits", false).unwrap();
    h.server.agent_prompt(pane, "write auto.txt").unwrap();
    done(&mut h, pane, "edited");
    assert!(h.dir.join("auto.txt").exists());
    assert!(
        h.events(pane).iter().all(|e| e["kind"] != "permission"),
        "no inbox item for an accepted edit"
    );
    assert_eq!(
        requests(&h, "session/set_mode").last().unwrap()["modeId"],
        "acceptEdits"
    );
    // No Bypass for ACP agents.
    assert!(
        h.server
            .agent_set_mode(pane, "bypassPermissions", true)
            .is_err()
    );
}

#[test]
fn acp_file_access_stays_in_the_folder() {
    let mut h = Harness::new("acp-confine");
    let outside = super::agent_panes::tests::scratch("acp-outside");
    let target = outside.join("escaped.txt");
    let pane = h.new_acp(Some(&format!("escape {}", target.display())));
    done(&mut h, pane, "escape refused");
    assert!(!target.exists(), "a write outside the folder went through");
    let said = texts(&h, pane);
    assert!(
        said[0].starts_with("refused: perch refused to write"),
        "{said:?}"
    );
    assert!(said[0].contains("outside"), "{said:?}");
    assert!(h.events(pane).iter().any(|e| {
        e["kind"] == "notice"
            && e["text"]
                .as_str()
                .unwrap()
                .starts_with("Refused a file write")
    }));

    // Into .git: refused too.
    std::fs::create_dir_all(h.dir.join(".git")).unwrap();
    let hook = h.dir.join(".git/config");
    h.server
        .agent_prompt(pane, &format!("escape {}", hook.display()))
        .unwrap();
    done(&mut h, pane, "git refused");
    assert!(!hook.exists());

    // Reads inside work; terminals are refused.
    std::fs::write(h.dir.join("in.txt"), "inside").unwrap();
    h.server.agent_prompt(pane, "read in.txt").unwrap();
    done(&mut h, pane, "read");
    h.server.agent_prompt(pane, "terminal").unwrap();
    done(&mut h, pane, "terminal");
    let said = texts(&h, pane);
    assert!(said.contains(&"read: inside".to_string()), "{said:?}");
    assert!(said.contains(&"terminal refused".to_string()), "{said:?}");
    std::fs::remove_dir_all(outside).unwrap();
}

#[test]
fn an_untrusted_folder_gets_no_writes() {
    let mut h = Harness::new("acp-untrusted");
    h.server.trust.untrust(&h.dir).unwrap();
    let file = h.dir.join("x.txt");
    let pane = h.new_acp(Some(&format!("escape {}", file.display())));
    done(&mut h, pane, "refused");
    assert!(!file.exists());
    assert!(texts(&h, pane)[0].contains("not trusted"));
}

#[test]
fn an_acp_session_loads_again_after_a_daemon_restart() {
    let mut h = Harness::with_store("acp-restart");
    let pane = h.new_acp(Some("first"));
    done(&mut h, pane, "reply");
    let session = h.server.panes[&pane]
        .agent
        .as_ref()
        .unwrap()
        .session_id
        .clone()
        .unwrap();
    let request = ask(&mut h, pane, "hang");

    let mut h = h.restart();
    let (&pane, _) = h.server.panes.iter().next().expect("agent pane restored");
    assert!(h.events(pane).iter().any(|e| e["kind"] == "decision"
        && e["behavior"] == "lost"
        && e["request_id"] == request.as_str()));
    h.server.agent_prompt(pane, "after restart").unwrap();
    done(&mut h, pane, "reply after restart");
    let loads = requests(&h, "session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["sessionId"], session.as_str());
    // The replayed history is not repeated in the pane.
    assert_eq!(
        texts(&h, pane)
            .iter()
            .filter(|t| *t == "echo: first")
            .count(),
        1
    );
    assert_eq!(texts(&h, pane).last().unwrap(), "echo: after restart");
    let prompts = requests(&h, "session/prompt");
    assert_eq!(prompts.last().unwrap()["sessionId"], session.as_str());
}

#[test]
fn acp_threads_are_searched_and_hand_off() {
    let mut h = Harness::with_store("acp-search");
    let pane = h.new_acp(Some("find the qqacp bug"));
    done(&mut h, pane, "reply");
    let req: crate::proto::Request =
        serde_json::from_value(json!({"op": "search", "query": "qqacp", "provider": "acp"}))
            .unwrap();
    let reply = h.server.request(req);
    let results = reply["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"));
    assert!(!results.is_empty(), "{reply}");
    assert_eq!(results[0]["provider"], "acp");

    h.server
        .command(
            0,
            Command::AgentHandoff {
                pane,
                provider: "claude".into(),
            },
        )
        .unwrap();
    h.pump("claude reply", |s| {
        s.panes[&pane].agent.as_deref().unwrap().spec.provider == "claude"
            && s.panes[&pane].state == AgentState::Done
    });
    let a = h.server.panes[&pane].agent.as_deref().unwrap();
    assert_eq!(a.meta().parked, ["acp"]);
    let divider = h
        .events(pane)
        .into_iter()
        .find(|e| e["kind"] == "handoff")
        .unwrap();
    assert_eq!(divider["from"], "acp");
}

#[test]
fn an_agent_with_another_protocol_version_is_stopped() {
    let mut h = Harness::new("acp-version");
    let _ = h.new_acp(None);
    let preset = h
        .server
        .cfg
        .presets
        .iter_mut()
        .find(|p| p.name == "fake-acp")
        .unwrap();
    preset.env.insert("FAKE_ACP_VERSION".into(), "2".into());
    let pane = h.new_acp(None);
    h.pump("refused", |s| {
        s.panes[&pane]
            .agent
            .as_ref()
            .unwrap()
            .in_memory(0, 100)
            .unwrap()
            .iter()
            .any(|(_, j)| j.contains("ACP version 2"))
    });
    assert!(!h.server.panes[&pane].agent.as_ref().unwrap().acp_ready());
}

#[test]
fn review_fixes_hold() {
    let mut h = Harness::new("acp-review");
    let pane = h.new_acp(None);
    h.pump("session", |s| {
        s.panes[&pane].agent.as_ref().unwrap().acp_ready()
    });

    // A FIFO is refused at once instead of blocking the daemon.
    let fifo = h.dir.join("pipe");
    let c = std::ffi::CString::new(fifo.display().to_string()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    h.server.agent_prompt(pane, "read pipe").unwrap();
    done(&mut h, pane, "fifo refused");
    let said = texts(&h, pane);
    assert!(
        said.last().unwrap().contains("not a regular file"),
        "{said:?}"
    );

    // A write inside the folder that no allowed edit named is refused, and
    // so is one into an agent's settings.
    for name in ["plain.txt", "opencode.json"] {
        let file = h.dir.join(name);
        h.server
            .agent_prompt(pane, &format!("escape {}", file.display()))
            .unwrap();
        done(&mut h, pane, "unasked write");
        assert!(!file.exists(), "{name} was written");
    }
    let said = texts(&h, pane);
    assert!(
        said[said.len() - 2].contains("no edit of this file"),
        "{said:?}"
    );
    assert!(
        said[said.len() - 1].contains("never lets an agent write"),
        "{said:?}"
    );

    // A hard link to a file elsewhere is never written through.
    let outside = super::agent_panes::tests::scratch("acp-hardlink");
    std::fs::write(outside.join("target"), "keep").unwrap();
    std::fs::hard_link(outside.join("target"), h.dir.join("link.txt")).unwrap();
    let request = ask(&mut h, pane, "write link.txt");
    h.server
        .agent_answer(pane, &request, None, AgentDecision::Allow, None, None)
        .unwrap();
    done(&mut h, pane, "hard link refused");
    assert_eq!(
        std::fs::read_to_string(outside.join("target")).unwrap(),
        "keep"
    );
    std::fs::remove_dir_all(outside).unwrap();

    // Options sharing an id: declined, never mapped.
    h.server.agent_prompt(pane, "dupe").unwrap();
    done(&mut h, pane, "dupe");
    assert_eq!(
        texts(&h, pane).last().unwrap(),
        r#"dupe: {"outcome": "cancelled"}"#
    );

    // Ctrl+C on an open request: the inbox item goes, marked lost.
    let request = ask(&mut h, pane, "hang");
    h.server.agent_interrupt(pane).unwrap();
    let agent = h.server.panes[&pane].agent.as_ref().unwrap();
    assert!(agent.pending.is_empty());
    assert!(h.events(pane).iter().any(|e| e["kind"] == "decision"
        && e["behavior"] == "lost"
        && e["request_id"] == request.as_str()));
    done(&mut h, pane, "cancelled");
}

#[test]
fn read_returns_the_last_acp_reply() {
    let mut h = Harness::new("acp-read-reply");
    let pane = h.new_acp(Some("first"));
    done(&mut h, pane, "reply");
    let read = |h: &mut Harness| {
        let req = serde_json::from_value(json!({"op": "read", "pane": pane})).unwrap();
        h.server.request(req)
    };
    // What `perch read --reply` and the MCP `read_agent` tool print.
    assert_eq!(read(&mut h)["reply"], "echo: first");
    h.server.agent_prompt(pane, "second").unwrap();
    done(&mut h, pane, "second reply");
    assert_eq!(read(&mut h)["reply"], "echo: second");
    // A turn with tool calls ends on its last message.
    h.server.agent_prompt(pane, "terminal").unwrap();
    done(&mut h, pane, "terminal");
    assert_eq!(read(&mut h)["reply"], "terminal refused");
}

#[test]
fn read_returns_the_last_codex_and_claude_reply() {
    let mut h = Harness::new("read-reply-others");
    let codex = h.new_codex(Some("from codex"));
    done(&mut h, codex, "codex reply");
    let claude = h.new_agent();
    h.server.agent_prompt(claude, "from claude").unwrap();
    done(&mut h, claude, "claude reply");
    for (pane, want) in [(codex, "echo: from codex"), (claude, "echo: from claude")] {
        let req = serde_json::from_value(json!({"op": "read", "pane": pane})).unwrap();
        assert_eq!(h.server.request(req)["reply"], want);
    }
    // A failed turn leaves no reply, not the one before it.
    h.server.agent_prompt(codex, "limit").unwrap();
    h.pump("failed turn", |s| {
        !s.panes[&codex].agent.as_ref().unwrap().busy
    });
    assert!(
        h.events(codex)
            .iter()
            .any(|e| e["kind"] == "turn_end" && e["is_error"] == true)
    );
    let req = serde_json::from_value(json!({"op": "read", "pane": codex})).unwrap();
    assert_eq!(h.server.request(req)["reply"], Value::Null);
}
