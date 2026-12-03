use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use tungstenite::Message;

use super::session::{Session, SpawnSpec};
use super::*;
use crate::config::Preset;
use crate::proto::{Area, Command, PROTOCOL_VERSION, PaneSize, ResizeReport};
use crate::transport;
use crate::view::PaneView;

const TIMEOUT: Duration = Duration::from_secs(5);

struct TestDaemon {
    socket: PathBuf,
    thread: Option<JoinHandle<Result<()>>>,
}

impl TestDaemon {
    fn start(cfg: Config) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!("/tmp/amux-test-{}-{stamp}", std::process::id()));
        let socket = dir.join("test.sock");
        let path = socket.clone();
        let daemon = Self {
            socket,
            thread: Some(thread::spawn(move || serve_at(cfg, "test".into(), path))),
        };
        let deadline = Instant::now() + TIMEOUT;
        while UnixStream::connect(&daemon.socket).is_err() {
            assert!(Instant::now() < deadline, "test daemon did not start");
            thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    fn legacy(&self, line: &str) -> Value {
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        writeln!(stream, "{line}").unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    fn wait(&mut self) {
        let deadline = Instant::now() + TIMEOUT;
        while !self.thread.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline, "test daemon did not stop");
            thread::sleep(Duration::from_millis(10));
        }
        self.thread.take().unwrap().join().unwrap().unwrap();
        assert!(!self.socket.exists());
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = ipc::request_at(&self.socket, &Request::KillServer);
            let _ = thread.join();
        }
        let _ = std::fs::remove_dir_all(self.socket.parent().unwrap());
    }
}

#[test]
fn websocket_hello_output_and_legacy_requests_share_socket() {
    let mut daemon = TestDaemon::start(Config::default());
    let dir = daemon.socket.parent().unwrap();
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    // The test fixture and direct serve entry point share the lifetime lock.
    assert!(serve_at(Config::default(), "test".into(), daemon.socket.clone()).is_err());

    let stream = UnixStream::connect(&daemon.socket).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let (mut socket, _) = tungstenite::client("ws://localhost/", stream).unwrap();
    socket
        .send(Message::Text(
            format!(r#"{{"t":"hello","proto":{PROTOCOL_VERSION},"kind":"tui","name":"test"}}"#)
                .into(),
        ))
        .unwrap();
    let welcome = socket.read().unwrap().into_text().unwrap();
    let welcome: Value = serde_json::from_str(&welcome).unwrap();
    assert_eq!(welcome["t"], "welcome");
    assert_eq!(welcome["proto"], PROTOCOL_VERSION);
    assert_eq!(welcome["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(welcome["env"], "test");
    assert!(welcome["client_id"].as_u64().unwrap() > 0);
    assert!(dir.join("test-claude-settings.json").is_file());
    assert!(dir.join("test-claude-mcp.json").is_file());
    assert!(matches!(
        transport::decode_server(socket.read().unwrap()).unwrap(),
        ServerMsg::State { workspaces, .. } if workspaces.is_empty()
    ));

    let stream = UnixStream::connect(&daemon.socket).unwrap();
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut wrong_version = tungstenite::client("ws://localhost/", stream).unwrap().0;
    wrong_version
        .send(Message::Text(
            format!(
                r#"{{"t":"hello","proto":{},"kind":"tui","name":"old"}}"#,
                PROTOCOL_VERSION + 1
            )
            .into(),
        ))
        .unwrap();
    assert!(matches!(
        transport::decode_server(wrong_version.read().unwrap()).unwrap(),
        ServerMsg::Error { message } if message.contains("protocol")
    ));

    let reply = daemon.legacy(r#"{"op":"spawn","command":"printf hi; exec sleep 30"}"#);
    let pane = reply["pane"]["id"].as_u64().unwrap() as u32;
    loop {
        if let Message::Binary(frame) = socket.read().unwrap() {
            assert_eq!(frame[0], 0);
            assert_eq!(frame[1..5], pane.to_be_bytes());
            assert_eq!(frame[5..13], (frame.len() as u64 - 13).to_be_bytes());
            assert_eq!(&frame[13..], b"hi");
            break;
        }
    }

    assert_eq!(
        daemon.legacy(r#"{"kind":"done","message":"legacy hook"}"#)["ok"],
        true
    );
    let reply = daemon.legacy(r#"{"op":"list"}"#);
    assert_eq!(reply["panes"][0]["message"], "legacy hook");

    drop(socket);
    let reply = daemon.legacy(&format!(r#"{{"op":"read","pane":{pane}}}"#));
    assert_eq!(reply["screen"], "hi");
    assert_eq!(daemon.legacy(r#"{"op":"kill_server"}"#)["ok"], true);
    daemon.wait();
    assert!(
        !daemon
            .socket
            .parent()
            .unwrap()
            .join("test-claude-mcp.json")
            .exists()
    );
}

#[test]
fn daemon_exits_after_closing_its_last_pane_by_default() {
    let mut daemon = TestDaemon::start(Config::default());
    let pane = daemon.legacy(r#"{"op":"spawn","command":"exec sleep 30"}"#)["pane"]["id"]
        .as_u64()
        .unwrap();
    assert_eq!(
        daemon.legacy(&format!(r#"{{"op":"close","pane":{pane}}}"#))["ok"],
        true
    );
    daemon.wait();
}

#[test]
fn scripted_pty_output_matches_client_screen_across_resize_and_reattach() {
    let mut cfg = Config {
        close_on_clean_exit: false,
        ..Config::default()
    };
    cfg.presets.push(Preset {
        name: "scripted".into(),
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            r"printf '\033[31mred\033[0m\nsecond\n\033[2;4H!'; IFS= read -r line; printf '\033[4;1H\033[32mfinished\033[0m'".into(),
        ],
        claude_hooks: false,
        env: Default::default(),
    });
    let daemon = TestDaemon::start(cfg);
    let attach =
        || transport::attach(UnixStream::connect(&daemon.socket).unwrap(), "test").unwrap();
    let (send, client) = attach();
    let start = |id| ClientMsg::Cmd {
        id,
        command: Command::NewWorkspace {
            preset: "scripted".into(),
            cwd_from: None,
            area: Area {
                width: 42,
                height: 14,
            },
            if_empty: true,
            cwd: None,
            argv: None,
        },
    };
    send(start(1));
    send(start(2)); // Another client's empty-start request must be a no-op.

    let mut view: Option<PaneView> = None;
    let mut resize_sent = false;
    let mut input_sent = false;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let message = client
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        match message {
            ServerMsg::State { mut panes, .. } => {
                let Some(meta) = panes.pop() else { continue };
                assert_eq!(meta.id, 1);
                assert!(panes.is_empty());
                if let Some(view) = &mut view {
                    view.apply_meta(meta);
                } else {
                    assert_eq!(meta.size, (12, 40));
                    view = Some(PaneView::new(meta));
                }
                if view.as_ref().unwrap().meta.size == (18, 30) && !input_sent {
                    input_sent = true;
                    send(ClientMsg::Input {
                        pane: 1,
                        bytes: vec![b'\r'],
                    });
                }
            }
            ServerMsg::Output { pane: 1, bytes, .. } => {
                let view = view
                    .as_mut()
                    .expect("state must announce pane before output");
                view.parser.process(&bytes);
                if !resize_sent && view.parser.screen().contents().contains("sec!nd") {
                    resize_sent = true;
                    send(ClientMsg::ResizeReport(ResizeReport {
                        ws: 1,
                        area: Area {
                            width: 32,
                            height: 20,
                        },
                        panes: vec![PaneSize {
                            id: 1,
                            rows: 18,
                            cols: 30,
                        }],
                    }));
                }
            }
            ServerMsg::Reply { result, .. } => {
                result.unwrap();
            }
            ServerMsg::Exited { pane: 1, code: 0 } => break,
            _ => {}
        }
    }
    let view = view.unwrap();
    let reply = daemon.legacy(r#"{"op":"read","pane":1}"#);
    let server_text = reply["screen"].as_str().unwrap();
    assert_eq!(view.meta.size, (18, 30));
    for text in ["red", "sec!nd", "finished"] {
        assert!(server_text.contains(text));
    }
    assert_eq!(server_text, view.parser.screen().contents());

    drop(send);
    drop(client);
    let (_send, client) = attach();
    let ServerMsg::State { mut panes, .. } = client.recv_timeout(TIMEOUT).unwrap() else {
        panic!("initial state must precede snapshots")
    };
    let mut restored = PaneView::new(panes.pop().unwrap());
    let ServerMsg::SnapshotBegin {
        pane: 1,
        rows,
        cols,
        offset,
        ..
    } = client.recv_timeout(TIMEOUT).unwrap()
    else {
        panic!("expected a snapshot header")
    };
    restored.reset_parser(rows, cols);
    let ServerMsg::Snapshot {
        pane: 1,
        offset: body_offset,
        bytes,
    } = client.recv_timeout(TIMEOUT).unwrap()
    else {
        panic!("expected a snapshot body")
    };
    assert_eq!(offset, body_offset);
    assert!(offset > 0);
    restored.parser.process(&bytes);
    assert_eq!(restored.parser.screen().contents(), server_text);
}

#[test]
fn attach_snapshot_restores_scrollback_and_both_terminal_grids() {
    let (send, _events) = mpsc::channel();
    let mut session = Session::spawn(
        1,
        "test",
        SpawnSpec {
            command: &["/bin/true".into()],
            cwd: Some(Path::new("/tmp")),
            env: vec![],
        },
        5,
        24,
        2_500,
        send,
    )
    .unwrap();
    session.reap();
    for n in 0..2_100 {
        session.process(format!("\x1b[31mhistory {n} 界\x1b[0m\r\n").as_bytes());
    }
    session.process(
        b"\x1b]0;test title\x07\x1b[?2004h\x1b[5;1Hnormal\x1b[?1049h\x1b[2;3Halternate\x1b[?25l",
    );
    let (begin, snapshot) = session.snapshot();
    let ServerMsg::SnapshotBegin {
        rows, cols, offset, ..
    } = begin
    else {
        panic!()
    };
    let ServerMsg::Snapshot {
        bytes,
        offset: body_offset,
        ..
    } = snapshot
    else {
        panic!()
    };
    assert_eq!(offset, body_offset);
    assert!(bytes.ends_with(b"\x1b]0;test title\x07"));
    let mut view = PaneView::new(session.meta());
    view.reset_parser(rows, cols);
    view.parser.process(&bytes);

    assert!(view.parser.screen().alternate_screen());
    assert!(view.parser.screen().bracketed_paste());
    assert!(view.parser.screen().hide_cursor());
    assert_eq!(
        view.parser.screen().contents(),
        session.parser.screen().contents()
    );
    assert_eq!(
        view.parser.screen().cursor_position(),
        session.parser.screen().cursor_position()
    );

    let live = b"\x1b[?1049l!";
    view.parser.process(live);
    session.process(live);
    assert!(!view.parser.screen().alternate_screen());
    assert_eq!(
        view.parser.screen().contents(),
        session.parser.screen().contents()
    );
    assert_eq!(view.parser.screen().scrollback_len(), 2_000);
    let expected = session.parser.screen_mut();
    let actual = view.parser.screen_mut();
    assert_eq!(expected.scrollback(), 0);
    for offset in (1..=2_000).step_by(5) {
        expected.set_scrollback(offset);
        actual.set_scrollback(offset);
        assert!(
            actual.rows(0, cols).eq(expected.rows(0, cols)),
            "offset {offset}"
        );
        assert!(
            actual
                .rows_formatted(0, cols)
                .eq(expected.rows_formatted(0, cols)),
            "offset {offset}"
        );
    }
}
