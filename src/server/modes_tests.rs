//! Permission modes (#62): every mode starts Claude with its flag, changes
//! reach a running agent, and only a client outside every pane picks Auto
//! or Bypass; presets and schedules never run in them.

use serde_json::{Value, json};

use super::agent_panes::tests::{Harness, fake_preset};
use super::remote::access;
use crate::auth::Scope;
use crate::proto::{AgentDecision, Area, ClientMsg, Command, Request, SpawnReq};

fn log(h: &Harness, key: &str) -> Vec<Value> {
    std::fs::read_to_string(h.dir.join("fake.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| v.get(key).cloned())
        .collect()
}

fn last_argv(h: &Harness) -> Vec<String> {
    serde_json::from_value(log(h, "argv").last().unwrap().clone()).unwrap()
}

fn flag_value(argv: &[String], flag: &str) -> Option<String> {
    let i = argv.iter().position(|a| a == flag)?;
    argv.get(i + 1).cloned()
}

fn new_agent(mode: Option<&str>, confirm: bool, h: &Harness) -> Command {
    Command::NewAgent {
        provider: None,
        preset: Some("fake-agent".into()),
        cwd: Some(h.dir.clone()),
        cwd_from: None,
        model: None,
        effort: None,
        prompt: None,
        area: Area {
            width: 80,
            height: 24,
        },
        permission_mode: mode.map(String::from),
        confirm_bypass: confirm,
        continue_from: None,
        chat: None,
    }
}

fn set_mode(pane: u32, mode: &str, confirm: bool) -> Command {
    Command::AgentSetMode {
        pane,
        mode: mode.into(),
        confirm_bypass: confirm,
    }
}

fn mode_of(h: &Harness, pane: u32) -> String {
    h.server.panes[&pane]
        .agent
        .as_ref()
        .unwrap()
        .meta()
        .permission_mode
}

fn running(h: &Harness, pane: u32) -> bool {
    let agent = h.server.panes[&pane].agent.as_ref().unwrap();
    agent.session_id.is_some() && agent.running()
}

#[test]
fn every_mode_starts_claude_with_its_flag() {
    for mode in [
        "default",
        "acceptEdits",
        "plan",
        "auto",
        "bypassPermissions",
    ] {
        let mut h = Harness::new(&format!("mode-start-{mode}"));
        h.attach(8);
        h.server
            .command(8, new_agent(Some(mode), true, &h))
            .unwrap();
        let pane = *h.server.panes.keys().max().unwrap();
        h.pump("init", |s| {
            s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
        });
        let argv = last_argv(&h);
        assert_eq!(
            flag_value(&argv, "--permission-mode").as_deref(),
            Some(mode)
        );
        assert!(argv.contains(&"--permission-prompt-tool".to_string()));
        assert!(!argv.iter().any(|a| a.contains("dangerously")), "{argv:?}");
        assert_eq!(mode_of(&h, pane), mode);
    }
}

#[test]
fn bypass_and_unknown_modes_need_a_confirm_and_a_real_mode() {
    let mut h = Harness::new("mode-start-refused");
    h.attach(8);
    let refused = h
        .server
        .command(8, new_agent(Some("bypassPermissions"), false, &h))
        .unwrap_err();
    assert!(refused.contains("confirm"), "{refused}");
    for bad in ["dontAsk", "bypass", ""] {
        assert!(h.server.command(8, new_agent(Some(bad), true, &h)).is_err());
    }
    assert!(h.server.panes.is_empty(), "nothing started");
}

#[test]
fn mode_changes_reach_the_running_agent() {
    let mut h = Harness::new("mode-change");
    h.attach(8);
    let pane = h.new_agent();
    h.pump("init", |s| {
        s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
    });
    let session = h.server.panes[&pane]
        .agent
        .as_ref()
        .unwrap()
        .session_id
        .clone()
        .unwrap();

    for mode in ["acceptEdits", "auto", "plan"] {
        h.server.command(8, set_mode(pane, mode, false)).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !log(&h, "set_mode").contains(&json!(mode)) {
            assert!(std::time::Instant::now() < deadline, "{mode} never arrived");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(mode_of(&h, pane), mode);
    }
    assert_eq!(
        log(&h, "argv").len(),
        1,
        "no restart for Claude's own switch"
    );
    let marks: Vec<Value> = h
        .events(pane)
        .into_iter()
        .filter(|e| e["kind"] == "mode")
        .collect();
    assert_eq!(marks.len(), 3);
    assert_eq!(marks[0]["from"], "default");
    assert_eq!(marks[0]["to"], "acceptEdits");

    // Bypass needs the confirm, then restarts the idle agent into it,
    // resuming its session.
    let refused = h
        .server
        .command(8, set_mode(pane, "bypassPermissions", false))
        .unwrap_err();
    assert!(refused.contains("confirm"), "{refused}");
    assert_eq!(mode_of(&h, pane), "plan");
    h.server
        .command(8, set_mode(pane, "bypassPermissions", true))
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while log(&h, "argv").len() < 2 {
        assert!(std::time::Instant::now() < deadline, "no restart");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let argv = last_argv(&h);
    assert_eq!(
        flag_value(&argv, "--permission-mode").as_deref(),
        Some("bypassPermissions")
    );
    assert!(argv.contains(&format!("--resume={session}")), "{argv:?}");
    assert_eq!(mode_of(&h, pane), "bypassPermissions");
    h.pump("bypass running", |s| {
        s.panes[&pane].agent.as_ref().unwrap().running()
    });

    // Leaving Bypass restarts too: only a new process surely runs without it.
    h.server
        .command(8, set_mode(pane, "default", false))
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while log(&h, "argv").len() < 3 {
        assert!(std::time::Instant::now() < deadline, "no restart");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let argv = last_argv(&h);
    assert_eq!(
        flag_value(&argv, "--permission-mode").as_deref(),
        Some("default")
    );
    assert!(argv.contains(&format!("--resume={session}")), "{argv:?}");
    assert_eq!(mode_of(&h, pane), "default");
}

#[test]
fn leaving_bypass_mid_turn_switches_now_and_restarts_after_the_turn() {
    let mut h = Harness::new("mode-leave-busy");
    h.attach(8);
    h.server
        .command(8, new_agent(Some("bypassPermissions"), true, &h))
        .unwrap();
    let pane = *h.server.panes.keys().max().unwrap();
    h.pump("init", |s| running_now(s, pane));
    h.server.agent_prompt(pane, "touch mid.txt").unwrap();
    h.pump("permission", |s| {
        !s.panes[&pane].agent.as_ref().unwrap().pending.is_empty()
    });
    h.server
        .command(8, set_mode(pane, "default", false))
        .unwrap();
    assert_eq!(mode_of(&h, pane), "default");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !log(&h, "set_mode").contains(&json!("default")) {
        assert!(std::time::Instant::now() < deadline, "no switch now");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(log(&h, "argv").len(), 1, "the turn is not cut short");
    let request = h.server.panes[&pane].agent.as_ref().unwrap().pending[0]
        .meta
        .request_id
        .clone();
    let generation = h.server.panes[&pane].agent.as_ref().unwrap().generation;
    h.server
        .agent_answer(pane, &request, None, AgentDecision::Allow, None, None)
        .unwrap();
    h.pump("restart after the turn", |s| {
        s.panes[&pane].agent.as_ref().unwrap().generation > generation
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while log(&h, "argv").len() < 2 {
        assert!(std::time::Instant::now() < deadline, "no restart");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let argv = last_argv(&h);
    assert_eq!(
        flag_value(&argv, "--permission-mode").as_deref(),
        Some("default")
    );
    assert!(!h.server.panes[&pane].agent.as_ref().unwrap().relaunch);
}

#[test]
fn panes_cannot_prompt_an_agent_in_auto_or_bypass() {
    let mut h = Harness::new("mode-prompt-in-pane");
    h.attach(8);
    h.attach_as(7, true);
    let pane = h.new_agent();
    h.pump("init", |s| running_now(s, pane));
    let prompt = |text: &str| Command::AgentPrompt {
        pane,
        text: text.into(),
    };
    for (mode, confirm) in [("auto", false), ("bypassPermissions", true)] {
        h.server.command(8, set_mode(pane, mode, confirm)).unwrap();
        h.pump("running", |s| {
            s.panes[&pane].agent.as_ref().unwrap().running()
        });
        let refused = h.server.command(7, prompt("from a pane")).unwrap_err();
        assert!(refused.contains("outside perch's panes"), "{refused}");
        // Typed into the pane by a client inside a pane.
        h.server.input_as_client(7, pane, b"typed in a pane\r");
        let reply = h.server.request(Request::Send {
            from: None,
            token: None,
            pane,
            text: "sent from a pane".into(),
            enter: true,
            in_pane: true,
        });
        assert_eq!(reply["ok"], false, "{reply}");
        assert!(log(&h, "prompt").is_empty(), "{mode}: nothing reached it");
        let notice = h
            .events(pane)
            .into_iter()
            .rfind(|e| e["kind"] == "notice" && e["level"] == "error")
            .expect("an error notice for the typed prompt");
        assert!(
            notice["text"]
                .as_str()
                .unwrap()
                .contains("outside perch's panes"),
            "{notice}"
        );
    }
    // A mode that asks first takes prompts from a pane as before.
    h.server
        .command(8, set_mode(pane, "acceptEdits", false))
        .unwrap();
    h.pump("running", |s| {
        s.panes[&pane].agent.as_ref().unwrap().running()
    });
    h.server.command(7, prompt("from a pane")).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while log(&h, "prompt").is_empty() {
        assert!(std::time::Instant::now() < deadline, "no prompt");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(log(&h, "prompt"), vec![json!("from a pane")]);
}

#[test]
fn bypass_is_refused_mid_turn() {
    let mut h = Harness::new("mode-busy");
    h.attach(8);
    let pane = h.new_agent();
    h.server.agent_prompt(pane, "hang").unwrap();
    h.pump("permission", |s| {
        !s.panes[&pane].agent.as_ref().unwrap().pending.is_empty()
    });
    let refused = h
        .server
        .command(8, set_mode(pane, "bypassPermissions", true))
        .unwrap_err();
    assert!(refused.contains("between turns"), "{refused}");
    assert_eq!(mode_of(&h, pane), "default");
    assert_eq!(log(&h, "argv").len(), 1, "not restarted");
}

#[test]
fn clients_inside_panes_cannot_change_or_pick_modes() {
    let mut h = Harness::new("mode-in-pane");
    let pane = h.new_agent();
    h.pump("init", |s| running_now(s, pane));
    h.attach_as(7, true);
    for (mode, confirm) in [
        ("bypassPermissions", true),
        ("auto", false),
        ("plan", false),
    ] {
        let refused = h
            .server
            .command(7, set_mode(pane, mode, confirm))
            .unwrap_err();
        assert!(refused.contains("inside a perch pane"), "{refused}");
    }
    let refused = h
        .server
        .command(7, new_agent(Some("bypassPermissions"), true, &h))
        .unwrap_err();
    assert!(refused.contains("inside a perch pane"), "{refused}");
    assert_eq!(h.server.panes.len(), 1);
    assert_eq!(mode_of(&h, pane), "default");
    assert!(log(&h, "set_mode").is_empty(), "nothing reached the agent");
    assert!(running(&h, pane));
}

fn running_now(s: &super::Server, pane: u32) -> bool {
    s.panes[&pane].agent.as_ref().unwrap().session_id.is_some()
}

#[test]
fn view_devices_cannot_change_modes() {
    let message = ClientMsg::Cmd {
        id: 1,
        command: set_mode(1, "bypassPermissions", true),
    };
    assert!(Scope::View.check(access(&message)).is_err());
    assert!(Scope::Full.check(access(&message)).is_ok());
}

#[test]
fn presets_schedules_and_spawned_agents_never_run_in_auto_or_bypass() {
    for mode in ["auto", "bypassPermissions"] {
        let mut h = Harness::new(&format!("mode-preset-{mode}"));
        let mut preset = fake_preset(&h.dir.join("fake.log"));
        preset.name = "loose".into();
        preset.permission_mode = Some(mode.into());
        h.server.cfg.presets.push(preset);
        // A new agent from that preset (as the web form or a schedule run
        // starts one).
        let mut cmd = new_agent(None, true, &h);
        if let Command::NewAgent { preset, .. } = &mut cmd {
            *preset = Some("loose".into());
        }
        let refused = h.server.command(8, cmd).unwrap_err();
        assert!(refused.contains("never run in"), "{refused}");
        // `perch spawn --preset` and the MCP spawn_agent tool, which a pane
        // may call.
        let reply = h.server.request(Request::Spawn(SpawnReq {
            preset: Some("loose".into()),
            cwd: Some(h.dir.display().to_string()),
            ..SpawnReq::default()
        }));
        assert_eq!(reply["ok"], false, "{reply}");
        assert!(h.server.panes.is_empty(), "{mode}: nothing started");
        assert!(log(&h, "argv").is_empty());
    }
}

#[test]
fn a_chosen_mode_does_not_outlive_the_daemon() {
    let mut h = Harness::with_store("mode-restore");
    h.attach(8);
    h.server
        .command(8, new_agent(Some("bypassPermissions"), true, &h))
        .unwrap();
    let pane = *h.server.panes.keys().max().unwrap();
    h.pump("init", |s| running_now(s, pane));
    let h = h.restart();
    let pane = *h.server.panes.keys().next().unwrap();
    assert_eq!(mode_of(&h, pane), "default", "the preset's mode again");
    let mark = h
        .events(pane)
        .into_iter()
        .rfind(|e| e["kind"] == "mode")
        .expect("a mode marker");
    assert_eq!(mark["from"], "bypassPermissions");
    assert_eq!(mark["to"], "default");
}

#[test]
fn schedules_refuse_auto_and_bypass_presets() {
    let mut h = Harness::new("mode-schedule");
    let mut preset = fake_preset(&h.dir.join("fake.log"));
    preset.name = "loose".into();
    preset.permission_mode = Some("bypassPermissions".into());
    h.server.cfg.presets.push(preset);
    let reply = h.server.request(Request::ScheduleSave {
        schedule: serde_json::from_value(json!({
            "name": "nightly", "cron": "@daily", "preset": "loose",
            "prompt": "go", "cwd": h.dir, "enabled": true,
        }))
        .unwrap(),
    });
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(
        reply["error"].as_str().unwrap().contains("never run in"),
        "{reply}"
    );
}

#[test]
fn codex_switches_modes_by_restarting_its_thread_and_has_no_bypass() {
    let mut h = Harness::new("mode-codex");
    h.attach(8);
    let pane = h.new_codex(Some("hello"));
    h.pump("reply", |s| {
        s.panes[&pane].state == crate::proto::AgentState::Done
    });
    let refused = h
        .server
        .command(8, set_mode(pane, "bypassPermissions", true))
        .unwrap_err();
    assert!(refused.contains("no permission mode"), "{refused}");
    assert!(h.server.command(8, set_mode(pane, "auto", false)).is_err());
    h.server
        .command(8, set_mode(pane, "read-only", false))
        .unwrap();
    assert_eq!(mode_of(&h, pane), "read-only");
    let log = h.dir.join("fake.log");
    h.pump("read-only resume", |_| {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .any(|v| v["request"] == "thread/resume" && v["params"]["sandbox"] == "read-only")
    });
}

#[test]
fn an_agent_in_auto_or_bypass_is_never_resumed_unattended() {
    const RESETS: u64 = 1_800_000_000;
    for (mode, confirm) in [("auto", false), ("bypassPermissions", true)] {
        let mut h = Harness::new(&format!("mode-resume-{mode}"));
        h.server.clock = Some((RESETS - 3600) * 1000);
        h.attach(8);
        h.server
            .command(8, new_agent(Some(mode), confirm, &h))
            .unwrap();
        let pane = *h.server.panes.keys().max().unwrap();
        h.pump("init", |s| running_now(s, pane));
        h.server
            .agent_prompt(pane, &format!("limit {RESETS}"))
            .unwrap();
        h.pump("usage limit", |s| {
            s.panes[&pane].agent.as_deref().unwrap().limit.is_some()
        });
        let limit = |h: &Harness| {
            h.server.panes[&pane]
                .agent
                .as_deref()
                .unwrap()
                .limit
                .clone()
        };
        assert_eq!(limit(&h).unwrap().resume_at, None, "{mode}");
        let notice = h
            .events(pane)
            .into_iter()
            .rfind(|e| e["kind"] == "notice")
            .unwrap();
        assert!(
            notice["text"]
                .as_str()
                .unwrap()
                .contains("never resumes unattended"),
            "{notice}"
        );
        // Even with a resume time (a switch into the mode while parked).
        h.server
            .panes
            .get_mut(&pane)
            .unwrap()
            .agent
            .as_deref_mut()
            .unwrap()
            .limit
            .as_mut()
            .unwrap()
            .resume_at = Some(RESETS + 60);
        let prompts = log(&h, "prompt").len();
        h.server.clock = Some((RESETS + 3600) * 1000);
        h.server.tick();
        assert!(limit(&h).is_some(), "{mode}: still parked");
        assert_eq!(log(&h, "prompt").len(), prompts, "{mode}: no resume prompt");
        // Resume now, from outside every pane, still works.
        h.server.command(8, Command::AgentResume { pane }).unwrap();
        assert!(limit(&h).is_none());
    }
}
