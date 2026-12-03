use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use tungstenite::{Message, WebSocket};

use super::session::{Session, SpawnSpec};
use super::*;
use crate::app::App;
use crate::config::Preset;
use crate::event::AppEvent;
use crate::proto::{Area, Command, PROTOCOL_VERSION, PaneSize, ResizeReport, Resume, Subscription};
use crate::transport;
use crate::view::PaneView;

const TIMEOUT: Duration = Duration::from_secs(5);

struct TestDaemon {
    socket: PathBuf,
    thread: Option<JoinHandle<Result<()>>>,
}

impl TestDaemon {
    fn start(cfg: Config) -> Self {
        Self::start_with(|_| cfg)
    }

    fn start_with(configure: impl FnOnce(&Path) -> Config) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!("/tmp/perch-test-{}-{stamp}", std::process::id()));
        let socket = dir.join("test.sock");
        let path = socket.clone();
        let cfg = configure(&dir);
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

    fn connect(&self) -> WebSocket<UnixStream> {
        let (socket, _) =
            transport::open_client(UnixStream::connect(&self.socket).unwrap(), "test").unwrap();
        socket.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
        socket
    }

    fn screen_contains(&self, pane: PaneId, expected: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let reply = self.legacy(&format!(r#"{{"op":"read","pane":{pane}}}"#));
            if reply["screen"]
                .as_str()
                .unwrap_or_default()
                .contains(expected)
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "screen did not contain {expected:?}: {reply}"
            );
            thread::sleep(Duration::from_millis(10));
        }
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

fn subscribe(socket: &mut WebSocket<UnixStream>, pane: PaneId, resume: Option<Resume>) {
    let message = ClientMsg::Subscribe {
        panes: vec![Subscription { id: pane, resume }],
    };
    socket
        .send(transport::encode_client(&message).unwrap())
        .unwrap();
}

fn receive(socket: &mut WebSocket<UnixStream>) -> ServerMsg {
    loop {
        let frame = socket.read().unwrap();
        if matches!(frame, Message::Binary(_) | Message::Text(_)) {
            return transport::decode_server(frame).unwrap();
        }
    }
}

fn receive_snapshot(socket: &mut WebSocket<UnixStream>, pane: PaneId) -> (Resume, Vec<u8>) {
    loop {
        if let ServerMsg::SnapshotBegin {
            pane: actual,
            epoch,
            offset,
            ..
        } = receive(socket)
        {
            assert_eq!(actual, pane);
            let ServerMsg::Snapshot {
                pane: actual,
                offset: body_offset,
                bytes,
            } = receive(socket)
            else {
                panic!("expected atomic snapshot pair");
            };
            assert_eq!((actual, body_offset), (pane, offset));
            return (Resume { epoch, offset }, bytes);
        }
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

fn notification_daemon() -> TestDaemon {
    TestDaemon::start_with(|dir| {
        let socket = dir.join("test.sock");
        ipc::ensure_socket_dir(&socket).unwrap();
        let script = dir.join("notify.sh");
        std::fs::write(
            &script,
            r#"cd -- "$(dirname -- "$0")" || exit 1
printf '%s\n' "$PERCH_TITLE" "$PERCH_MESSAGE" "$PERCH_RING_KIND" "$PERCH_PANE" "$PERCH_WORKSPACE" > ring.tmp &&
    mv ring.tmp ring.env
"#,
        )
        .unwrap();
        let mut cfg = Config::default();
        cfg.notify.command = format!("exec sh '{}'", script.display());
        cfg
    })
}

fn capture_ring(daemon: &TestDaemon, message: &str) -> String {
    let reply = daemon.legacy(r#"{"op":"spawn","command":"exec sleep 30","name":"ring test"}"#);
    let pane = reply["pane"]["id"].as_u64().unwrap();
    assert_eq!(
        daemon.legacy(&json!({"pane": pane, "kind": "attention", "message": message}).to_string())
            ["ok"],
        true
    );

    let output = daemon.socket.with_file_name("ring.env");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match std::fs::read_to_string(&output) {
            Ok(output) => return output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                assert!(
                    Instant::now() < deadline,
                    "notification command did not run"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("could not read notification output: {error}"),
        }
    }
}

#[test]
fn notify_command_delivers_ring_without_attached_clients() {
    let daemon = notification_daemon();
    assert_eq!(
        capture_ring(&daemon, "approval needed"),
        "perch · ring test\napproval needed\nattention\n1\nring test\n"
    );
}

#[test]
fn notify_command_treats_shell_syntax_in_ring_message_as_data() {
    let daemon = notification_daemon();
    let marker = daemon.socket.with_file_name("unexpected");
    let message = format!(
        "$(touch '{}'); touch '{}'",
        marker.display(),
        marker.display()
    );
    let output = capture_ring(&daemon, &message);
    assert_eq!(output.lines().nth(1), Some(message.as_str()));
    assert!(!marker.exists());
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
    subscribe(
        &mut socket,
        pane,
        Some(Resume {
            epoch: 0,
            offset: 0,
        }),
    );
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
fn panes_get_a_token_and_legacy_from_without_one_is_rejected() {
    let daemon = TestDaemon::start(Config::default());
    let pane = daemon.legacy(
        r#"{"op":"spawn","command":"sh -c 'echo len=${#PERCH_PANE_TOKEN}; exec sleep 30'"}"#,
    )["pane"]["id"]
        .as_u64()
        .unwrap();
    daemon.screen_contains(pane as PaneId, "len=43");

    let reply = daemon.legacy(&format!(r#"{{"op":"read","from":{pane},"pane":{pane}}}"#));
    assert_eq!(reply["ok"], false);
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("without a pane token")
    );
    let reply = daemon.legacy(&format!(
        r#"{{"op":"read","from":{pane},"token":"bogus","pane":{pane}}}"#
    ));
    assert_eq!(reply["ok"], false);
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
    let mut client = daemon.connect();
    let mut send = |message| {
        client
            .send(transport::encode_client(&message).unwrap())
            .unwrap()
    };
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
        assert!(Instant::now() < deadline);
        let message = receive(&mut client);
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
                    subscribe(&mut client, 1, None);
                }
                if view.as_ref().unwrap().meta.size == (18, 30) && !input_sent {
                    input_sent = true;
                    let message = ClientMsg::Input {
                        pane: 1,
                        bytes: vec![b'\r'],
                    };
                    client
                        .send(transport::encode_client(&message).unwrap())
                        .unwrap();
                }
            }
            ServerMsg::SnapshotBegin {
                pane: 1,
                epoch,
                offset,
                rows,
                cols,
            } => {
                view.as_mut()
                    .unwrap()
                    .begin_snapshot(Resume { epoch, offset }, rows, cols);
            }
            ServerMsg::Snapshot {
                pane: 1,
                offset,
                bytes,
            } => {
                view.as_mut().unwrap().apply_snapshot(offset, &bytes);
            }
            ServerMsg::Output {
                pane: 1,
                offset,
                bytes,
            } => {
                assert!(view.as_mut().unwrap().apply_output(offset, &bytes));
            }
            ServerMsg::Size {
                pane: 1,
                epoch,
                rows,
                cols,
                ..
            } => {
                view.as_mut().unwrap().resize(epoch, rows, cols);
            }
            ServerMsg::Reply { result, .. } => {
                result.unwrap();
            }
            ServerMsg::Exited { pane: 1, code: 0 } => break,
            _ => {}
        }
        if !resize_sent
            && view
                .as_ref()
                .is_some_and(|view| view.parser.screen().contents().contains("sec!nd"))
        {
            resize_sent = true;
            let message = ClientMsg::ResizeReport(ResizeReport {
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
            });
            client
                .send(transport::encode_client(&message).unwrap())
                .unwrap();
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

    drop(client);
    let mut client = daemon.connect();
    let ServerMsg::State { mut panes, .. } = receive(&mut client) else {
        panic!("initial state must precede snapshots")
    };
    let mut restored = PaneView::new(panes.pop().unwrap());
    subscribe(
        &mut client,
        1,
        Some(Resume {
            epoch: 0,
            offset: view.resume().unwrap().offset,
        }),
    );
    let (position, bytes) = receive_snapshot(&mut client, 1);
    assert_eq!(position.epoch, 1);
    assert!(position.offset > 0);
    restored.begin_snapshot(position, 18, 30);
    restored.apply_snapshot(position.offset, &bytes);
    assert_eq!(restored.parser.screen().contents(), server_text);
}

#[test]
fn subscribes_with_exact_replay_or_snapshot_when_history_is_unavailable() {
    let daemon = TestDaemon::start(Config::default());
    let pane = daemon.legacy(
        r#"{"op":"spawn","command":"/bin/sh -c 'stty -echo; printf first; read -r line; printf second; read -r line; head -c 1100000 /dev/zero; printf last; exec sleep 30'"}"#,
    )["pane"]["id"].as_u64().unwrap() as PaneId;
    daemon.screen_contains(pane, "first");
    let mut before = daemon.connect();
    assert!(matches!(receive(&mut before), ServerMsg::State { .. }));
    subscribe(&mut before, pane, None);
    let (start, bytes) = receive_snapshot(&mut before, pane);
    assert_eq!(bytes, b"first", "a complete first epoch is replayed raw");
    drop(before);

    assert_eq!(
        daemon.legacy(&format!(r#"{{"op":"send","pane":{pane},"text":""}}"#))["ok"],
        true
    );
    daemon.screen_contains(pane, "firstsecond");
    let mut client = daemon.connect();
    assert!(matches!(receive(&mut client), ServerMsg::State { .. }));
    subscribe(&mut client, pane, Some(start));
    loop {
        match receive(&mut client) {
            ServerMsg::Output {
                pane: actual,
                offset,
                bytes,
            } => {
                assert_eq!((actual, offset), (pane, start.offset + 6));
                assert_eq!(bytes, b"second");
                break;
            }
            ServerMsg::SnapshotBegin { .. } => panic!("matching resume must replay bytes"),
            _ => {}
        }
    }

    assert_eq!(
        daemon.legacy(&format!(r#"{{"op":"send","pane":{pane},"text":""}}"#))["ok"],
        true
    );
    daemon.screen_contains(pane, "firstsecondlast");
    let mut client = daemon.connect();
    assert!(matches!(receive(&mut client), ServerMsg::State { .. }));
    subscribe(&mut client, pane, Some(start));
    let (position, _) = receive_snapshot(&mut client, pane);
    assert_eq!(position.epoch, start.epoch);
    assert_eq!(position.offset, start.offset + 6 + 1_100_000 + 4);
}

#[test]
fn stalled_socket_drains_to_snapshot_and_contiguous_live_output() {
    let daemon = TestDaemon::start(Config::default());
    let pane = daemon.legacy(
        r#"{"op":"spawn","command":"/bin/sh -c 'stty -echo; printf start; read -r line; head -c 4194304 /dev/zero; printf ready; read -r line; printf live; exec sleep 30'"}"#,
    )["pane"]["id"].as_u64().unwrap() as PaneId;
    daemon.screen_contains(pane, "start");
    let mut stalled = daemon.connect();
    assert!(matches!(receive(&mut stalled), ServerMsg::State { .. }));
    subscribe(&mut stalled, pane, None);
    let (start, _) = receive_snapshot(&mut stalled, pane);
    assert_eq!(
        daemon.legacy(&format!(r#"{{"op":"send","pane":{pane},"text":""}}"#))["ok"],
        true
    );
    // Let the entire burst reach the parser without reading the WebSocket.
    daemon.screen_contains(pane, "startready");
    let (recovered, _) = receive_snapshot(&mut stalled, pane);
    assert_eq!(recovered.epoch, start.epoch);
    assert_eq!(recovered.offset, start.offset + 4_194_304 + 5);
    assert_eq!(
        daemon.legacy(&format!(r#"{{"op":"send","pane":{pane},"text":""}}"#))["ok"],
        true
    );
    loop {
        if let ServerMsg::Output {
            pane: actual,
            offset,
            bytes,
        } = receive(&mut stalled)
        {
            assert_eq!((actual, offset), (pane, recovered.offset + 4));
            assert_eq!(bytes, b"live");
            break;
        }
    }
}

#[test]
fn tui_reconnects_and_resumes_the_existing_parser() {
    let daemon = TestDaemon::start(Config::default());
    let pane = daemon.legacy(
        r#"{"op":"spawn","command":"/bin/sh -c 'stty -echo; printf start; read -r line; printf resumed; exec sleep 30'"}"#,
    )["pane"]["id"].as_u64().unwrap() as PaneId;
    daemon.screen_contains(pane, "start");
    let stream = UnixStream::connect(&daemon.socket).unwrap();
    let initial_socket = stream.try_clone().unwrap();
    let (send, events) = transport::attach(stream, "test", daemon.socket.clone()).unwrap();
    let mut app = App::new(Config::default(), send);
    app.layout(ratatui::layout::Rect::new(0, 0, 100, 40));
    let deadline = Instant::now() + TIMEOUT;
    let checkpoint = loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        app.handle(event);
        if let Some(position) = app.views.get(&pane).and_then(PaneView::resume)
            && position.epoch > 0
        {
            break position;
        }
    };
    assert_eq!(checkpoint.offset, 5);
    initial_socket.shutdown(Shutdown::Both).unwrap();
    loop {
        let event = events.recv_timeout(TIMEOUT).unwrap();
        let reconnecting = matches!(&event, AppEvent::ServerReconnecting);
        app.handle(event);
        if reconnecting {
            break;
        }
    }
    assert_eq!(
        daemon.legacy(&format!(r#"{{"op":"send","pane":{pane},"text":""}}"#))["ok"],
        true
    );
    daemon.screen_contains(pane, "startresumed");
    let deadline = Instant::now() + TIMEOUT;
    let mut same_daemon_reconnect = false;
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap();
        match &event {
            AppEvent::ServerReconnected { same_daemon: true } => same_daemon_reconnect = true,
            AppEvent::Server(ServerMsg::SnapshotBegin { .. }) => panic!("TUI should resume"),
            _ => {}
        }
        app.handle(event);
        let view = &app.views[&pane];
        if view.parser.screen().contents() == "startresumed" {
            assert!(same_daemon_reconnect);
            assert_eq!(
                view.resume(),
                Some(Resume {
                    offset: 12,
                    ..checkpoint
                })
            );
            break;
        }
    }
}

#[test]
fn snapshot_waits_for_synchronized_output_across_reads() {
    let (send, _events) = mpsc::sync_channel(8);
    let mut session = Session::spawn(
        1,
        "test",
        SpawnSpec {
            command: &["/bin/true".into()],
            cwd: None,
            env: vec![],
        },
        5,
        24,
        20,
        send,
    )
    .unwrap();
    session.reap();
    session.process(b"\x1b[?20");
    session.process(b"26hpartial");
    assert!(session.snapshot().is_none());
    session.process(b" finished\x1b[?2026");
    assert!(session.snapshot().is_none());
    session.process(b"l");
    let (_, body) = session.snapshot().unwrap();
    assert!(matches!(
        body,
        ServerMsg::Snapshot { bytes, .. } if bytes == b"\x1b[?2026hpartial finished\x1b[?2026l"
    ));
}

#[test]
fn attach_snapshot_restores_scrollback_and_both_terminal_grids() {
    let (send, _events) = mpsc::sync_channel(8);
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
    let (begin, snapshot) = session.snapshot().unwrap();
    let ServerMsg::SnapshotBegin {
        rows,
        cols,
        epoch,
        offset,
        ..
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
    view.begin_snapshot(Resume { epoch, offset }, rows, cols);
    view.apply_snapshot(offset, &bytes);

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
