//! TestBackend snapshots of the main TUI states (#58), at 120x40 and 80x24,
//! from recorded fake-provider events. `PERCH_UPDATE_SNAPSHOTS=1` rewrites
//! the files in src/testdata/tui/.

use std::cell::RefCell;
use std::rc::Rc;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use serde_json::{Value, json};

use crate::app::{App, Overlay};
use crate::config::{Config, Theme};
use crate::event::AppEvent;
use crate::layout::Node;
use crate::proto::{
    ClientMsg, Command, PaneMeta, Request, Ring, RingKind, ServerMsg, WorkspaceMeta,
};
use crate::theme::{Depth, Palette};

type Sent = Rc<RefCell<Vec<ClientMsg>>>;

fn app(depth: Depth) -> (App, Sent) {
    let sent: Sent = Rc::default();
    let s = sent.clone();
    let mut app = App::new(Config::default(), move |m| s.borrow_mut().push(m));
    app.pal = Palette::with_depth(&Theme::default(), depth);
    app.now_ms = Some(1_000_000);
    app.clock = Some("12:00".into());
    app.home.folder = "/srv/app".into();
    app.handle_message(ServerMsg::Welcome {
        proto: 1,
        version: "test".into(),
        env: "devbox".into(),
        client_id: 1,
        instance: "i".into(),
        features: ["agents", "rooms", "watchers", "schedules", "composer"]
            .map(String::from)
            .to_vec(),
        chats_dir: None,
    });
    (app, sent)
}

fn agent_meta(extra: Value) -> Value {
    let mut a = json!({
        "id": "ag-1", "provider": "claude", "permission_mode": "default",
        "last_event": 8, "busy": false, "running": true, "pending": [],
        "meters": {"context_tokens": 42000, "context_window": 200000, "run_ms": 252000,
                   "cost": {"micro_usd": 310000, "provider": "claude"}}
    });
    for (k, v) in extra.as_object().unwrap() {
        a[k] = v.clone();
    }
    a
}

fn pane(id: u32, title: &str, agent: Option<Value>) -> PaneMeta {
    serde_json::from_value(json!({
        "id": id, "title": title, "name": null, "cwd": "/srv/app", "branch": "fix-tests",
        "project": "/srv/app", "fg": "", "ring": null, "working": false, "exited": null,
        "last_message": null, "parent": null, "state": "starting", "size": [20, 80],
        "scrollback": 100, "agent": agent
    }))
    .unwrap()
}

fn state(app: &mut App, panes: Vec<PaneMeta>) {
    let ids: Vec<u32> = panes.iter().map(|p| p.id).collect();
    let root = ids[1..]
        .iter()
        .fold(Node::Leaf(ids[0]), |acc, id| Node::Split {
            split: crate::layout::Split::Horizontal,
            ratio: 0.5,
            a: Box::new(acc),
            b: Box::new(Node::Leaf(*id)),
        });
    let ws = WorkspaceMeta {
        id: 1,
        name: None,
        root,
        focus: ids[0],
        worktree: None,
    };
    app.handle_message(ServerMsg::State {
        rev: 1,
        workspaces: vec![ws],
        panes,
        usage: Vec::new(),
        clients: 0,
    });
}

fn events(app: &mut App, pane: u32, events: Vec<Value>) {
    let raw = events
        .iter()
        .map(|e| serde_json::value::RawValue::from_string(e.to_string()).unwrap())
        .collect();
    app.handle_message(ServerMsg::AgentEvents {
        pane,
        agent: "ag-1".into(),
        reset: false,
        events: raw,
    });
}

fn recorded() -> Vec<Value> {
    vec![
        json!({"id":1,"ts":0,"kind":"session","session_id":"s-123","model":"m"}),
        json!({"id":2,"ts":0,"kind":"user","text":"Fix the failing parser test"}),
        json!({"id":3,"ts":0,"kind":"text","text":"## Plan\n\nThe test fails on **empty input**:\n\n- read `parse.rs`\n- fix the guard\n\n```rust\nif input.is_empty() { return None; }\n```\n\n| file | change |\n|---|---|\n| parse.rs | guard |"}),
        json!({"id":4,"ts":0,"kind":"tool_use","tool_use_id":"t1","name":"Read","input":{"file_path":"src/parse.rs"}}),
        json!({"id":5,"ts":0,"kind":"tool_result","tool_use_id":"t1","is_error":false,"text":"fn parse() {}"}),
        json!({"id":6,"ts":0,"kind":"tool_use","tool_use_id":"t2","name":"Edit","input":{"file_path":"src/parse.rs","old_string":"a","new_string":"b\nc\nd"}}),
        json!({"id":7,"ts":0,"kind":"tool_result","tool_use_id":"t2","is_error":false,"text":"ok"}),
        json!({"id":8,"ts":0,"kind":"tool_use","tool_use_id":"t3","name":"Bash","input":{"command":"cargo test parser"}}),
    ]
}

fn render(app: &mut App, w: u16, h: u16) -> Buffer {
    app.layout(Rect::new(0, 0, w, h));
    let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
    term.draw(|f| super::draw(f, app)).unwrap();
    term.backend().buffer().clone()
}

fn text(buf: &Buffer) -> String {
    let a = buf.area;
    (0..a.height)
        .map(|y| {
            let mut row = String::new();
            let mut skip = 0;
            for x in 0..a.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                skip = unicode_width::UnicodeWidthStr::width(sym).saturating_sub(1);
                row.push_str(sym);
            }
            row.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn snapshot(name: &str, buf: &Buffer) {
    let got = text(buf);
    // No control character may reach the terminal from any state.
    assert!(
        !got.chars().any(|c| c.is_control() && c != '\n'),
        "{name}: control character in\n{got}"
    );
    let path = format!("{}/src/testdata/tui/{name}.txt", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("PERCH_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(std::path::Path::new(&path).parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{got}\n")).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|_| panic!("missing snapshot {path}; run with PERCH_UPDATE_SNAPSHOTS=1"));
    assert_eq!(got, want.trim_end_matches('\n'), "snapshot {name} changed");
}

fn key(app: &mut App, sent: &Sent, code: KeyCode, mods: KeyModifiers) {
    app.handle(AppEvent::Input(Event::Key(KeyEvent::new(code, mods))));
    // Answer every command so later keys are not deferred.
    let ids: Vec<u64> = sent
        .borrow()
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Cmd { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    for id in ids {
        app.handle_message(ServerMsg::Reply {
            id,
            result: Ok(Value::Null),
        });
    }
}

fn commands(sent: &Sent) -> Vec<Command> {
    sent.borrow()
        .iter()
        .filter_map(|m| match m {
            ClientMsg::Cmd { command, .. } => {
                Some(serde_json::from_value(serde_json::to_value(command).unwrap()).unwrap())
            }
            _ => None,
        })
        .collect()
}

fn working(depth: Depth) -> (App, Sent) {
    let (mut a, sent) = app(depth);
    let meta = agent_meta(json!({"busy": true, "meters": {"context_tokens": 42000,
        "context_window": 200000, "run_ms": 252000, "turn_started_ms": 988_000,
        "cost": {"micro_usd": 310000, "provider": "claude"}}}));
    let mut p = pane(1, "parser fix", Some(meta));
    p.working = true;
    p.state = crate::proto::AgentState::Working;
    state(&mut a, vec![p, pane(2, "shell", None)]);
    events(&mut a, 1, recorded());
    (a, sent)
}

fn permission_event(lines: usize) -> (Value, Value) {
    let cmd = (0..lines)
        .map(|i| format!("echo step {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let pending = json!({"request_id":"r1","tool_use_id":"t9","tool_name":"Bash",
        "description":"Run the migration","input":{"command": cmd},"blocked_path":null,
        "suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"echo:*"}],"behavior":"allow","destination":"session"}],
        "event":10,"number":1,"needs_review": lines > 1});
    let event = json!({"id":10,"ts":0,"kind":"permission","request_id":"r1","tool_use_id":"t9",
        "tool_name":"Bash","description":"Run the migration","input":{"command": cmd},
        "blocked_path":null,"suggestions":pending["suggestions"].clone(),"number":1,"needs_review": lines > 1});
    (pending, event)
}

fn asking(depth: Depth, lines: usize) -> (App, Sent) {
    let (mut a, sent) = app(depth);
    let (pending, event) = permission_event(lines);
    let mut p = pane(
        1,
        "parser fix",
        Some(agent_meta(json!({"pending": [pending], "last_event": 10}))),
    );
    p.ring = Some(Ring {
        kind: RingKind::Attention,
        message: "Bash wants to run".into(),
        at: std::time::SystemTime::UNIX_EPOCH,
    });
    p.state = crate::proto::AgentState::NeedsInput;
    state(&mut a, vec![p]);
    let mut ev = recorded();
    ev.push(
        json!({"id":9,"ts":0,"kind":"tool_result","tool_use_id":"t3","is_error":false,"text":"ok"}),
    );
    ev.push(event);
    events(&mut a, 1, ev);
    (a, sent)
}

#[test]
fn home_screens() {
    let (mut a, _) = app(Depth::True);
    snapshot("home-120x40", &render(&mut a, 120, 40));
    snapshot("home-80x24", &render(&mut a, 80, 24));
}

#[test]
fn agent_working_screens() {
    let (mut a, _) = working(Depth::True);
    let big = render(&mut a, 120, 40);
    snapshot("agent-working-120x40", &big);
    let t = text(&big);
    assert!(t.contains("⠋ Working · 12s · Ran cargo test parser"), "{t}");
    assert!(!t.contains("s-123"), "{t}");
    // Zoomed, the header has room for the meter.
    a.run(crate::app::Action::Zoom);
    let t = text(&render(&mut a, 120, 40));
    assert!(t.contains("ctx 21% · $0.31 · 4m 12s"), "{t}");
    a.run(crate::app::Action::Zoom);
    snapshot("agent-working-80x24", &render(&mut a, 80, 24));
}

#[test]
fn permission_card_screens_and_keys() {
    let (mut a, sent) = asking(Depth::True, 1);
    snapshot("agent-permission-120x40", &render(&mut a, 120, 40));
    snapshot("agent-permission-80x24", &render(&mut a, 80, 24));
    // The card's keys wait a moment after it comes up.
    key(&mut a, &sent, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(commands(&sent).is_empty());
    later(&mut a, 500);
    // Typing 'y' on the card allows, saying the whole input was shown.
    key(&mut a, &sent, KeyCode::Char('y'), KeyModifiers::NONE);
    let cmds = commands(&sent);
    assert!(
        matches!(cmds.last(), Some(Command::AgentAnswer { request_id, full_view: true, decision: crate::proto::AgentDecision::Allow, .. }) if request_id == "r1"),
        "{cmds:?}"
    );
    // A held or repeated key doesn't answer again.
    key(&mut a, &sent, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(commands(&sent).len(), cmds.len());
}

fn later(a: &mut App, ms: u64) {
    a.now_ms = Some(a.now_ms.unwrap() + ms);
}

#[test]
fn a_request_arriving_while_typing_leaves_the_keys_with_the_composer() {
    let (mut a, sent) = working(Depth::True);
    render(&mut a, 120, 40);
    for c in "say".chars() {
        key(&mut a, &sent, KeyCode::Char(c), KeyModifiers::NONE);
    }
    // The request comes in mid-word.
    let (pending, event) = permission_event(1);
    let mut p = pane(
        1,
        "parser fix",
        Some(agent_meta(json!({"pending": [pending], "last_event": 10}))),
    );
    p.state = crate::proto::AgentState::NeedsInput;
    state(&mut a, vec![p, pane(2, "shell", None)]);
    events(&mut a, 1, vec![event]);
    later(&mut a, 2000);
    for c in "yan".chars() {
        key(&mut a, &sent, KeyCode::Char(c), KeyModifiers::NONE);
    }
    assert!(
        !commands(&sent)
            .iter()
            .any(|c| matches!(c, Command::AgentAnswer { .. })),
        "{:?}",
        commands(&sent)
    );
    assert_eq!(a.chats[&1].draft, "sayyan");
}

#[test]
fn long_requests_need_the_full_view_before_allow_says_so() {
    let (mut a, sent) = asking(Depth::True, 30);
    let t = text(&render(&mut a, 120, 40));
    assert!(
        t.contains("… 20 more lines: v shows the whole input"),
        "{t}"
    );
    later(&mut a, 500);
    key(&mut a, &sent, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(matches!(
        commands(&sent).last(),
        Some(Command::AgentAnswer {
            full_view: false,
            ..
        })
    ));
    key(&mut a, &sent, KeyCode::Char('v'), KeyModifiers::NONE);
    later(&mut a, 2000);
    key(&mut a, &sent, KeyCode::Char('y'), KeyModifiers::NONE);
    assert!(matches!(
        commands(&sent).last(),
        Some(Command::AgentAnswer {
            full_view: true,
            ..
        })
    ));
    // Tab switches to writing; 'y' is then text, not an answer.
    let before = commands(&sent).len();
    key(&mut a, &sent, KeyCode::Tab, KeyModifiers::NONE);
    key(&mut a, &sent, KeyCode::Char('y'), KeyModifiers::NONE);
    assert_eq!(commands(&sent).len(), before);
    assert_eq!(a.chats[&1].draft, "y");
}

#[test]
fn inbox_and_status_bar() {
    let (mut a, _) = asking(Depth::True, 1);
    a.overlay = Overlay::Inbox { sel: 0 };
    snapshot("inbox-120x40", &render(&mut a, 120, 40));
    a.overlay = Overlay::None;
    let buf = render(&mut a, 80, 24);
    snapshot("inbox-80x24-closed", &buf);
    let status = text(&buf).lines().last().unwrap().to_string();
    assert!(status.contains("● devbox"), "{status}");
    assert!(status.contains("○ 0  ● 1 need you  ✓ 0"), "{status}");
}

#[test]
fn bypass_needs_the_confirm_and_shows_red() {
    let (mut a, sent) = working(Depth::True);
    a.run(crate::app::Action::ModePicker);
    snapshot("mode-picker-120x40", &render(&mut a, 120, 40));
    // Shift+Tab never reaches Bypass.
    for _ in 0..3 {
        a.overlay = Overlay::None;
        key(&mut a, &sent, KeyCode::BackTab, KeyModifiers::SHIFT);
    }
    assert!(
        commands(&sent).iter().all(
            |c| !matches!(c, Command::AgentSetMode { mode, .. } if mode == "bypassPermissions")
        )
    );
    // Picking Bypass opens the confirm; any key but shift+b cancels.
    a.overlay = Overlay::Mode {
        target: crate::app::ModeTarget::Pane(1),
        sel: 4,
    };
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(a.overlay, Overlay::Bypass { .. }));
    snapshot("bypass-confirm-120x40", &render(&mut a, 120, 40));
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(a.overlay, Overlay::None));
    assert!(
        commands(&sent).iter().all(
            |c| !matches!(c, Command::AgentSetMode { mode, .. } if mode == "bypassPermissions")
        )
    );
    a.overlay = Overlay::Mode {
        target: crate::app::ModeTarget::Pane(1),
        sel: 4,
    };
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut a, &sent, KeyCode::Char('B'), KeyModifiers::SHIFT);
    assert!(matches!(
        commands(&sent).last(),
        Some(Command::AgentSetMode { mode, confirm_bypass: true, .. }) if mode == "bypassPermissions"
    ));

    // The daemon switched it: the red badge shows in the pane and sidebar.
    let (mut b, _) = app(Depth::True);
    state(
        &mut b,
        vec![
            pane(
                1,
                "parser fix",
                Some(agent_meta(json!({"permission_mode": "bypassPermissions"}))),
            ),
            pane(2, "shell", None),
        ],
    );
    events(&mut b, 1, recorded());
    let buf = render(&mut b, 120, 40);
    snapshot("bypass-active-120x40", &buf);
    let t = text(&buf);
    assert!(t.contains("⚠ Bypass"), "{t}");
    let badge = (0..40)
        .flat_map(|y| (0..120).map(move |x| (x, y)))
        .find(|&(x, y)| buf[(x, y)].symbol() == "⚠" && buf[(x + 2, y)].symbol() == "B")
        .unwrap();
    assert_eq!(buf[badge].bg, b.pal.error);
}

#[test]
fn paused_at_the_limit() {
    let (mut a, _) = app(Depth::True);
    let meta = agent_meta(
        json!({"limit": {"provider":"claude","event":9,"reason":"five_hour","resets_at": 1_000_000_000u64, "resume_at": 1_000_000_060u64}}),
    );
    state(&mut a, vec![pane(1, "parser fix", Some(meta))]);
    let mut ev = recorded();
    ev.push(json!({"id":9,"ts":0,"kind":"limit","provider":"claude","reason":"five_hour","resets_at":1_000_000_000u64,"offer":["codex"]}));
    events(&mut a, 1, ev);
    let t = text(&render(&mut a, 120, 40));
    assert!(t.contains("Paused at the usage limit"), "{t}");
    assert!(
        t.contains("Claude hit its usage limit. It resets at"),
        "{t}"
    );
    assert!(t.contains("Parked: perch resumes this session at"), "{t}");
    assert!(t.contains("ctrl+r resume now"), "{t}");
}

#[test]
fn narrow_terminals_collapse_the_sidebar_without_overlap() {
    let (mut a, sent) = working(Depth::True);
    render(&mut a, 80, 24);
    assert!(a.sidebar_area.is_none());
    for (_, r) in &a.pane_rects {
        assert!(
            r.x >= a.main_area.x && r.right() <= a.main_area.right(),
            "{r:?}"
        );
        assert!(
            r.y >= a.main_area.y && r.bottom() <= a.main_area.bottom(),
            "{r:?}"
        );
    }
    assert!(a.main_area.bottom() <= a.status_area.y);
    // The toggle peeks at the sidebar over the panes.
    a.run(crate::app::Action::ToggleSidebar);
    let buf = render(&mut a, 80, 24);
    assert!(a.sidebar_area.is_some());
    snapshot("sidebar-peek-80x24", &buf);
    let _ = sent;
    render(&mut a, 120, 40);
    assert!(a.sidebar_area.is_some());
}

#[test]
fn colour_depths_stay_readable() {
    for (depth, check) in [
        (
            Depth::Ansi256,
            (|c: Color| !matches!(c, Color::Rgb(..))) as fn(Color) -> bool,
        ),
        (Depth::Ansi16, |c: Color| {
            !matches!(c, Color::Rgb(..) | Color::Indexed(_))
        }),
        (Depth::None, |c: Color| c == Color::Reset),
    ] {
        let (mut a, _) = asking(depth, 1);
        let buf = render(&mut a, 120, 40);
        let a2 = buf.area;
        for y in 0..a2.height {
            for x in 0..a2.width {
                let c = &buf[(x, y)];
                assert!(
                    check(c.fg) && check(c.bg),
                    "{depth:?} at {x},{y}: {:?}/{:?}",
                    c.fg,
                    c.bg
                );
            }
        }
        // The same words as in colour: nothing depends on colour alone.
        let t = text(&buf);
        assert!(
            t.contains("[1] Bash wants to run") && t.contains("y allow"),
            "{t}"
        );
        if depth == Depth::None {
            snapshot("agent-permission-no-color-120x40", &buf);
        }
    }
}

#[test]
fn agent_text_cannot_inject_escapes() {
    let (mut a, _) = app(Depth::True);
    state(
        &mut a,
        vec![pane(1, "x\x1b]0;pwned\x07", Some(agent_meta(json!({}))))],
    );
    events(
        &mut a,
        1,
        vec![
            json!({"id":1,"ts":0,"kind":"text","text":"\x1b[2J\x1b]52;c;aGk=\x07hello\u{202e}"}),
            json!({"id":2,"ts":0,"kind":"tool_use","tool_use_id":"t","name":"Bash\x1b[31m","input":{"command":"ls\x1b[1A"}}),
            json!({"id":3,"ts":0,"kind":"notice","level":"warn","text":"bad\x07bell"}),
        ],
    );
    let t = text(&render(&mut a, 120, 40));
    assert!(
        t.contains("<U+001B>[2J<U+001B>]52;c;aGk=<U+0007>hello<U+202E>"),
        "{t}"
    );
    assert!(t.contains("bad<U+0007>bell"), "{t}");
    assert!(!t.contains('\x1b') && !t.contains('\u{202e}'));
}

#[test]
fn home_starts_an_agent_with_the_chosen_mode() {
    let (mut a, sent) = app(Depth::True);
    render(&mut a, 120, 40);
    for c in "fix it".chars() {
        key(&mut a, &sent, KeyCode::Char(c), KeyModifiers::NONE);
    }
    // Shift+Tab in the task field cycles the safe modes: Ask -> Accept edits.
    key(&mut a, &sent, KeyCode::BackTab, KeyModifiers::SHIFT);
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        commands(&sent).last(),
        Some(Command::NewAgent { prompt: Some(p), permission_mode: Some(m), confirm_bypass: false, provider: Some(pr), .. })
            if p == "fix it" && m == "acceptEdits" && pr == "claude"
    ));
}

#[test]
fn a_bypass_confirm_is_for_one_folder() {
    let (mut a, sent) = app(Depth::True);
    render(&mut a, 120, 40);
    for c in "fix it".chars() {
        key(&mut a, &sent, KeyCode::Char(c), KeyModifiers::NONE);
    }
    a.home.field = 3;
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    a.overlay = Overlay::Mode {
        target: crate::app::ModeTarget::Home,
        sel: 4,
    };
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    key(&mut a, &sent, KeyCode::Char('B'), KeyModifiers::SHIFT);
    assert!(a.home.bypass_confirmed && a.home.mode == "bypassPermissions");
    // Another folder: the confirm is gone and the mode is Ask again.
    a.home.field = 1;
    key(&mut a, &sent, KeyCode::Char('x'), KeyModifiers::NONE);
    assert!(!a.home.bypass_confirmed);
    assert_eq!(a.home.mode, "default");
    a.home.field = 0;
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        commands(&sent).last(),
        Some(Command::NewAgent { permission_mode: Some(m), confirm_bypass: false, .. }) if m == "default"
    ));
}

fn watchers() -> Value {
    json!([{
        "id": 1, "name": "review comments", "source": {"type": "github_issues", "repo": "me/app"},
        "action": {"preset": "claude-agent", "prompt": "fix {{title}}", "cwd": "/srv/app"},
        "rev": 1, "last_poll": 990_000,
        "items": [{"id": 4, "watcher": 1, "rev": 1, "status": "pending",
            "title": "Crash on empty input\u{1b}[2J", "prompt": "fix", "created_ms": 900_000}]
    }])
}

fn schedules() -> Value {
    json!([{
        "id": 2, "name": "morning digest", "cron": "0 12 * * *", "preset": "claude-agent",
        "prompt": "Summarise the night", "cwd": "/srv/notes", "rev": 1, "next_run": 43_200_000u64,
        "runs": []
    }, {
        "id": 3, "name": "nightly tests", "cron": "0 6 * * *", "preset": "claude-agent",
        "prompt": "cargo test", "cwd": "/srv/app", "rev": 1,
        "runs": [{"id": 9, "schedule": 3, "scheduled_ms": 21_600_000u64,
            "started_ms": 21_600_000u64, "ended_ms": 21_600_500u64, "status": "done"}]
    }])
}

fn watch(app: &mut App) {
    app.handle_message(ServerMsg::Watchers {
        watchers: serde_json::from_value(watchers()).unwrap(),
    });
    app.handle_message(ServerMsg::Schedules {
        schedules: serde_json::from_value(schedules()).unwrap(),
    });
}

/// A thread that asks, a second agent, a room and watchers: every section
/// of the column.
fn full(depth: Depth) -> (App, Sent) {
    let (mut a, sent) = app(depth);
    let (pending, event) = permission_event(1);
    let mut main = pane(
        1,
        "parser fix",
        Some(agent_meta(json!({"pending": [pending], "last_event": 10,
            "model": "sonnet", "effort": "high"}))),
    );
    main.ring = Some(Ring {
        kind: RingKind::Attention,
        message: "Bash wants to run".into(),
        at: std::time::SystemTime::UNIX_EPOCH,
    });
    main.state = crate::proto::AgentState::NeedsInput;
    let mut member = pane(
        2,
        "Ada",
        Some(agent_meta(
            json!({"id": "ag-2", "profile": {"handle": "ada", "name": "Ada"}}),
        )),
    );
    member.parent = Some(1);
    state(&mut a, vec![main, member]);
    let mut ev = recorded();
    ev.push(
        json!({"id":9,"ts":0,"kind":"tool_result","tool_use_id":"t3","is_error":false,"text":"ok"}),
    );
    ev.push(event);
    events(&mut a, 1, ev);
    watch(&mut a);
    (a, sent)
}

#[test]
fn the_column_at_every_size() {
    for (w, h) in [(80, 24), (120, 40), (200, 50)] {
        let (mut a, _) = full(Depth::True);
        render(&mut a, w, h);
        if w < 100 {
            a.run(crate::app::Action::ToggleSidebar);
        }
        snapshot(&format!("sidebar-{w}x{h}"), &render(&mut a, w, h));
        // Hidden with one key.
        a.run(crate::app::Action::ToggleSidebar);
        let buf = render(&mut a, w, h);
        assert!(a.sidebar_area.is_none());
        assert_eq!(a.main_area.width, w);
        snapshot(&format!("sidebar-collapsed-{w}x{h}"), &buf);
    }
}

#[test]
fn watchers_sit_at_the_bottom_left_and_open_on_enter() {
    let (mut a, sent) = full(Depth::True);
    let t = text(&render(&mut a, 120, 40));
    let lines: Vec<&str> = t.lines().collect();
    let at = lines
        .iter()
        .position(|l| l.starts_with(" Watchers"))
        .unwrap();
    assert!(at > 30, "{t}");
    assert!(lines[at + 1].contains("review comments") && lines[at + 1].contains("1 waits"));
    assert!(lines[at + 2].contains("morning digest") && lines[at + 2].contains("next 12:00"));
    assert!(lines[at + 3].contains("nightly") && lines[at + 3].contains("ran 06:00, ok"));
    assert!(lines[39].contains("● devbox") && lines[39].contains("connected"));
    // Walk the column to the last row and open it.
    a.run(crate::app::Action::FocusSidebar);
    key(&mut a, &sent, KeyCode::End, KeyModifiers::NONE);
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        a.overlay,
        Overlay::Watch {
            watch: crate::app::Watch::Schedule(3),
            ..
        }
    ));
    let t = text(&render(&mut a, 120, 40));
    assert!(
        t.contains("schedule · nightly tests") && t.contains("0 6 * * *"),
        "{t}"
    );
    // Any other key closes it; a watcher's items show as text only.
    key(&mut a, &sent, KeyCode::Esc, KeyModifiers::NONE);
    a.overlay = Overlay::Watch {
        watch: crate::app::Watch::Watcher(1),
        sel: 0,
    };
    let buf = render(&mut a, 120, 40);
    snapshot("watcher-detail-120x40", &buf);
    assert!(text(&buf).contains("Crash on empty input<U+001B>[2J"));
    // The keys typed while walking never reached the composer.
    assert!(a.chats.get(&1).is_none_or(|c| c.draft.is_empty()));
}

#[test]
fn the_column_follows_the_daemon() {
    let (mut a, sent) = full(Depth::True);
    assert!(
        sent.borrow()
            .iter()
            .any(|m| matches!(m, ClientMsg::WatcherSubscribe))
    );
    assert!(
        sent.borrow()
            .iter()
            .any(|m| matches!(m, ClientMsg::ScheduleSubscribe))
    );
    let t = text(&render(&mut a, 120, 40));
    assert!(
        t.contains("Needs you") && t.contains("Rooms") && t.contains("@ada"),
        "{t}"
    );
    // The request is answered, the room and the watchers go away.
    a.handle_message(ServerMsg::Watchers { watchers: vec![] });
    a.handle_message(ServerMsg::Schedules { schedules: vec![] });
    let mut p = pane(7, "notes", Some(agent_meta(json!({}))));
    p.cwd = None;
    let ws = WorkspaceMeta {
        id: 2,
        name: Some("fresh".into()),
        root: Node::Leaf(7),
        focus: 7,
        worktree: None,
    };
    a.handle_message(ServerMsg::State {
        rev: 3,
        workspaces: vec![ws],
        panes: vec![p],
        usage: Vec::new(),
        clients: 0,
    });
    let t = text(&render(&mut a, 120, 40));
    assert!(
        t.contains("fresh") && t.contains("Nothing needs you"),
        "{t}"
    );
    assert!(
        t.contains("@mention a profile") && t.contains("None yet"),
        "{t}"
    );
    assert!(!t.contains("@ada") && !t.contains("morning digest"), "{t}");
}

#[test]
fn ctrl_k_searches_everything() {
    let (mut a, sent) = full(Depth::True);
    let none = KeyModifiers::NONE;
    key(&mut a, &sent, KeyCode::Char('k'), KeyModifiers::CONTROL);
    snapshot("palette-120x40", &render(&mut a, 120, 40));
    snapshot("palette-80x24", &render(&mut a, 80, 24));
    for c in "morning".chars() {
        key(&mut a, &sent, KeyCode::Char(c), none);
    }
    key(&mut a, &sent, KeyCode::Enter, none);
    assert!(matches!(a.overlay, crate::app::Overlay::Watch { .. }));
    key(&mut a, &sent, KeyCode::Esc, none);
    // `>` keeps to commands, `@` to agents and terminals.
    assert!(a.palette_items(">").iter().all(|i| i.group == "command"));
    assert!(
        a.palette_items("@")
            .iter()
            .all(|i| matches!(i.group, "agent" | "terminal"))
    );
    key(&mut a, &sent, KeyCode::Char('k'), KeyModifiers::CONTROL);
    for c in ">close workspace".chars() {
        key(&mut a, &sent, KeyCode::Char(c), none);
    }
    key(&mut a, &sent, KeyCode::Enter, none);
    let shown = text(&render(&mut a, 120, 40));
    assert!(shown.contains("Close workspace '"), "{shown}");
    let before = commands(&sent).len();
    key(&mut a, &sent, KeyCode::Char('y'), none);
    assert!(matches!(
        commands(&sent)[before..],
        [Command::CloseWorkspace {
            remove_worktree: false,
            force: false,
            ..
        }]
    ));
}

#[test]
fn palette_enter_runs_the_item_shown_even_if_the_list_shifts() {
    let (mut a, sent) = app(Depth::True);
    let none = KeyModifiers::NONE;
    state(&mut a, vec![pane(2, "shell", None), pane(3, "logs", None)]);
    key(&mut a, &sent, KeyCode::Char('b'), KeyModifiers::CONTROL);
    key(&mut a, &sent, KeyCode::Char('k'), KeyModifiers::CONTROL);
    for c in "@logs".chars() {
        key(&mut a, &sent, KeyCode::Char(c), none);
    }
    let crate::app::Overlay::Palette { picked, .. } = &a.overlay else {
        panic!("palette closed");
    };
    let want = *picked;
    assert!(matches!(want, Some(crate::app::palette::Pick::Pane(3))));
    // A pane opens that also matches and sorts first: Enter must still go to 3.
    let ws = WorkspaceMeta {
        id: 1,
        name: None,
        root: Node::Split {
            split: crate::layout::Split::Horizontal,
            ratio: 0.5,
            a: Box::new(Node::Leaf(4)),
            b: Box::new(Node::Split {
                split: crate::layout::Split::Horizontal,
                ratio: 0.5,
                a: Box::new(Node::Leaf(2)),
                b: Box::new(Node::Leaf(3)),
            }),
        },
        focus: 2,
        worktree: None,
    };
    a.handle_message(ServerMsg::State {
        rev: 2,
        workspaces: vec![ws],
        panes: vec![
            pane(4, "logs old", None),
            pane(2, "shell", None),
            pane(3, "logs", None),
        ],
        usage: Vec::new(),
        clients: 0,
    });
    let first = a.palette_items("@logs").first().map(|i| i.pick);
    assert_ne!(first, want, "the test needs the list to shift");
    key(&mut a, &sent, KeyCode::Enter, none);
    assert!(matches!(a.overlay, crate::app::Overlay::None));
    assert_eq!(a.focused(), Some(3));
}

#[test]
fn a_terminal_keeps_ctrl_k() {
    let (mut a, sent) = app(Depth::True);
    state(&mut a, vec![pane(2, "shell", None)]);
    key(&mut a, &sent, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert!(matches!(a.overlay, crate::app::Overlay::None));
    assert!(sent.borrow().iter().any(|m| matches!(
        m,
        ClientMsg::Input { bytes, .. } if bytes == &[0x0b]
    )));
    key(&mut a, &sent, KeyCode::Char('b'), KeyModifiers::CONTROL);
    key(&mut a, &sent, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert!(matches!(a.overlay, crate::app::Overlay::Palette { .. }));
}

/// The id of the newest request `want` picks.
fn asked(sent: &Sent, want: impl Fn(&Request) -> bool) -> u64 {
    sent.borrow()
        .iter()
        .rev()
        .find_map(|m| match m {
            ClientMsg::Request { id, req } if want(req) => Some(*id),
            _ => None,
        })
        .expect("a request")
}

fn reply(app: &mut App, id: u64, v: Value) {
    app.handle_message(ServerMsg::Reply { id, result: Ok(v) });
}

fn draft(app: &App) -> &str {
    &app.chats[&1].draft
}

#[test]
fn slash_and_at_complete_above_the_input() {
    let (mut a, sent) = working(Depth::True);
    let none = KeyModifiers::NONE;
    let profiles = asked(&sent, |r| matches!(r, Request::Profiles));
    reply(
        &mut a,
        profiles,
        json!({"ok": true, "profiles": [{"handle": "ada", "name": "Ada"}]}),
    );
    key(&mut a, &sent, KeyCode::Char('/'), none);
    let id = asked(&sent, |r| matches!(r, Request::AgentCommands { pane: 1 }));
    reply(
        &mut a,
        id,
        json!({"ok": true, "commands": [
            {"name": "compact", "description": "Clear history, keep a summary", "hint": "[instructions]"},
            {"name": "review", "description": "Review a change"},
        ]}),
    );
    snapshot("completions-80x24", &render(&mut a, 80, 24));
    // Enter picks; typed out, the next Enter sends it.
    key(&mut a, &sent, KeyCode::Enter, none);
    assert_eq!(draft(&a), "/compact ");
    assert!(a.completions(1).is_empty());
    key(&mut a, &sent, KeyCode::Enter, none);
    assert!(matches!(
        commands(&sent).last(),
        Some(Command::AgentPrompt { text, .. }) if text == "/compact"
    ));

    // `@`: profiles first, then the folder's files.
    for c in "see @a".chars() {
        key(&mut a, &sent, KeyCode::Char(c), none);
    }
    let id = asked(
        &sent,
        |r| matches!(r, Request::AgentFiles { query, .. } if query == "a"),
    );
    reply(&mut a, id, json!({"ok": true, "files": ["src/a.rs"]}));
    let labels: Vec<String> = a.completions(1).into_iter().map(|c| c.label).collect();
    assert_eq!(labels, ["@ada", "@src/a.rs"]);
    key(&mut a, &sent, KeyCode::Esc, none);
    assert!(a.completions(1).is_empty());
    key(&mut a, &sent, KeyCode::Backspace, none);
    key(&mut a, &sent, KeyCode::Char('a'), none);
    key(&mut a, &sent, KeyCode::Down, none);
    key(&mut a, &sent, KeyCode::Tab, none);
    assert_eq!(draft(&a), "see @src/a.rs ");
}

#[test]
fn a_line_naming_a_profile_goes_to_the_room() {
    let (mut a, sent) = working(Depth::True);
    let id = asked(&sent, |r| matches!(r, Request::Profiles));
    reply(
        &mut a,
        id,
        json!({"ok": true, "profiles": [{"handle": "ada", "name": "Ada"}]}),
    );
    a.handle(AppEvent::Input(Event::Paste("@ada look at this".into())));
    let before = commands(&sent).len();
    key(&mut a, &sent, KeyCode::Enter, KeyModifiers::NONE);
    let id = asked(
        &sent,
        |r| matches!(r, Request::RoomSay { thread: 1, handles, .. } if handles == &["ada"]),
    );
    assert_eq!(commands(&sent).len(), before);
    // Refused: the message comes back.
    reply(&mut a, id, json!({"ok": false, "error": "@ada is busy"}));
    assert_eq!(draft(&a), "@ada look at this");
}

#[test]
fn the_help_overlay_lists_every_binding() {
    let (mut a, sent) = full(Depth::True);
    key(&mut a, &sent, KeyCode::Char('b'), KeyModifiers::CONTROL);
    key(&mut a, &sent, KeyCode::Char('?'), KeyModifiers::NONE);
    snapshot("help-120x40", &render(&mut a, 120, 40));
    let all: String = super::help::lines(&a)
        .iter()
        .map(|l| l.to_string() + "\n")
        .collect();
    let cfg = Config::default();
    for (table, prefixed) in [(&cfg.keys.prefix, true), (&cfg.keys.direct, false)] {
        for (name, specs) in table {
            if name.starts_with("workspace_") {
                continue;
            }
            for spec in specs {
                let k = crate::keys::describe(spec);
                let what = crate::app::Action::describe(name);
                assert!(
                    all.lines().any(|l| l.contains(&k) && l.contains(what)),
                    "{name} {k} (prefix: {prefixed}) is missing:\n{all}"
                );
            }
        }
    }
    // Scrolling past the end keeps the last page.
    for _ in 0..30 {
        key(&mut a, &sent, KeyCode::PageDown, KeyModifiers::NONE);
    }
    let end = text(&render(&mut a, 80, 24));
    assert!(end.contains("keys live in"), "{end}");
}

#[test]
fn attaching_takes_the_welcome_before_the_state() {
    let sent: Sent = Rc::default();
    let s = sent.clone();
    let mut a = App::new(Config::default(), move |m| s.borrow_mut().push(m));
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(AppEvent::Server(ServerMsg::Welcome {
        proto: 1,
        version: "test".into(),
        env: "devbox".into(),
        client_id: 1,
        instance: "i".into(),
        features: vec!["watchers".into()],
        chats_dir: None,
    }))
    .unwrap();
    tx.send(AppEvent::Server(ServerMsg::State {
        rev: 1,
        workspaces: vec![],
        panes: vec![],
        usage: Vec::new(),
        clients: 0,
    }))
    .unwrap();
    assert!(a.attach_state(&rx).unwrap());
    assert_eq!(a.env, "devbox");
    assert!(
        sent.borrow()
            .iter()
            .any(|m| matches!(m, ClientMsg::WatcherSubscribe))
    );
}
