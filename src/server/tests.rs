use std::io::{BufRead, BufReader, Read, Write};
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
        Self::start_inner(configure, false)
    }

    /// A daemon with the loopback TCP listener on an ephemeral port.
    fn start_tcp() -> Self {
        Self::start_tcp_allowing(vec![])
    }

    /// Also accept these `Host` values, e.g. a forwarder in front of it.
    fn start_tcp_allowing(allowed_hosts: Vec<String>) -> Self {
        Self::start_inner(
            |_| {
                let mut cfg = Config::default();
                cfg.server.exit_when_empty = false;
                cfg.server.listen = Some("127.0.0.1:0".into());
                cfg.server.allowed_hosts = allowed_hosts;
                cfg
            },
            true,
        )
    }

    fn start_inner(configure: impl FnOnce(&Path) -> Config, tcp: bool) -> Self {
        Self::start_full(configure, tcp, |_| None)
    }

    /// `store` may open an agent store in the daemon's dir.
    fn start_full(
        configure: impl FnOnce(&Path) -> Config,
        tcp: bool,
        store: impl FnOnce(&Path) -> Option<store::Store>,
    ) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!("/tmp/perch-test-{}-{stamp}", std::process::id()));
        let socket = dir.join("test.sock");
        let path = socket.clone();
        let cfg = configure(&dir);
        let store = store(&dir);
        let daemon = Self {
            socket,
            thread: Some(thread::spawn(move || {
                let devices = tcp.then(|| path.with_file_name("devices.toml"));
                let config = path.with_file_name("config.toml");
                serve_at(cfg, "test".into(), path, devices, store, config)
            })),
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

    fn connect(&self) -> WebSocket<transport::Stream> {
        let (socket, _) = transport::open_client(
            UnixStream::connect(&self.socket).unwrap(),
            &transport::Endpoint::local("test", self.socket.clone()),
        )
        .unwrap();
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

fn subscribe(socket: &mut WebSocket<impl Read + Write>, pane: PaneId, resume: Option<Resume>) {
    let message = ClientMsg::Subscribe {
        panes: vec![Subscription { id: pane, resume }],
    };
    socket
        .send(transport::encode_client(&message).unwrap())
        .unwrap();
}

fn receive(socket: &mut WebSocket<impl Read + Write>) -> ServerMsg {
    loop {
        let frame = socket.read().unwrap();
        if matches!(frame, Message::Binary(_) | Message::Text(_)) {
            return transport::decode_server(frame).unwrap();
        }
    }
}

fn receive_snapshot(socket: &mut WebSocket<impl Read + Write>, pane: PaneId) -> (Resume, Vec<u8>) {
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

/// Spawn a pane that hands its PERCH_PANE_TOKEN to the test through a file.
fn spawn_with_token(daemon: &TestDaemon, name: &str) -> (u64, String) {
    let file = daemon.socket.with_file_name(format!("{name}.token"));
    let command = format!(
        r#"sh -c 'printf %s "$PERCH_PANE_TOKEN" > "{}"; exec sleep 30'"#,
        file.display()
    );
    let reply =
        daemon.legacy(&json!({"op": "spawn", "command": command, "name": name}).to_string());
    let pane = reply["pane"]["id"].as_u64().unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match std::fs::read_to_string(&file) {
            Ok(token) if token.len() == 43 => return (pane, token),
            _ => assert!(Instant::now() < deadline, "pane did not write its token"),
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn capture_ring(daemon: &TestDaemon, message: &str) -> String {
    let (pane, token) = spawn_with_token(daemon, "ring test");
    assert_eq!(
        daemon.legacy(
            &json!({"pane": pane, "kind": "attention", "message": message, "token": token})
                .to_string()
        )["ok"],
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
    assert!(
        serve_at(
            Config::default(),
            "test".into(),
            daemon.socket.clone(),
            None,
            None,
            daemon.socket.with_file_name("config.toml"),
        )
        .is_err()
    );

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
fn notify_naming_a_pane_needs_that_panes_token() {
    let daemon = TestDaemon::start(Config::default());
    let (a, token_a) = spawn_with_token(&daemon, "a");
    let (b, token_b) = spawn_with_token(&daemon, "b");
    let reply_of = |pane: u64| {
        daemon.legacy(&json!({"op": "read", "pane": pane}).to_string())["reply"].clone()
    };

    // Pane B forging a reply for pane A, with its own token or none at all.
    for forged in [
        json!({"pane": a, "kind": "done", "reply": "forged", "token": token_b}),
        json!({"op": "notify", "pane": a, "kind": "done", "reply": "forged", "token": token_b}),
        json!({"pane": a, "kind": "done", "reply": "forged"}),
        json!({"pane": 999, "kind": "attention", "message": "forged", "token": token_b}),
    ] {
        let reply = daemon.legacy(&forged.to_string());
        assert_eq!(reply["ok"], false, "{forged}");
        let error = reply["error"].as_str().unwrap();
        assert!(error.starts_with("notify for pane "), "{error}");
    }
    assert!(reply_of(a).is_null());

    let ok = json!({"pane": a, "kind": "done", "reply": "real", "token": token_a});
    assert_eq!(daemon.legacy(&ok.to_string())["ok"], true);
    assert_eq!(reply_of(a), "real");

    // A notify that names no pane rings the focused pane, as before.
    let unnamed = json!({"kind": "attention", "message": "from outside"});
    assert_eq!(daemon.legacy(&unnamed.to_string())["ok"], true);
    // But it sets no reply: that needs the pane's own token.
    let unnamed = json!({"kind": "done", "reply": "forged"});
    assert_eq!(daemon.legacy(&unnamed.to_string())["ok"], true);
    assert_eq!(reply_of(a), "real");
    assert!(reply_of(b).is_null());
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
        ..Preset::default()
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
            worktree: None,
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
    let (send, events) = transport::attach(
        stream.into(),
        transport::Endpoint::local("test", daemon.socket.clone()),
    )
    .unwrap();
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

/// #68: with the daemon a subreaper, a pane's exit status still reaches the
/// pane (the orphan reaper leaves it alone), and a closed pane is reaped.
#[cfg(target_os = "linux")]
#[test]
fn pane_exit_status_survives_the_orphan_reaper_and_closed_panes_are_reaped() {
    super::reaper::enable().unwrap();
    let spawn = |command: &str| {
        let (send, _events) = mpsc::sync_channel(8);
        Session::spawn(
            1,
            "test",
            SpawnSpec {
                command: &["sh".into(), "-c".into(), command.into()],
                cwd: None,
                env: vec![],
            },
            5,
            24,
            20,
            send,
        )
        .unwrap()
    };
    let mut exits = spawn("exit 3");
    // Let the reaper thread pass over the zombie a few times.
    thread::sleep(Duration::from_millis(2_500));
    assert_eq!(exits.reap(), 3);

    let mut closed = spawn("exec sleep 30");
    let pid = closed.pid().unwrap();
    closed.kill();
    let deadline = Instant::now() + TIMEOUT;
    while super::reaper::proc_stat(pid).is_some() {
        assert!(Instant::now() < deadline, "the closed pane stayed a zombie");
        thread::sleep(Duration::from_millis(20));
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

mod tcp {
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use tungstenite::client::IntoClientRequest;

    use super::*;
    use crate::transport::{Endpoint, Stream};

    const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";

    mod dictation;
    mod files;
    mod remote;

    /// Issue a code over the local socket. Returns (code, host:port).
    fn issue(daemon: &TestDaemon, label: &str, scope: &str) -> (String, String) {
        let reply = daemon.legacy(&format!(
            r#"{{"op":"pair","label":"{label}","scope":"{scope}"}}"#
        ));
        assert_eq!(reply["ok"], true, "{reply}");
        let code = reply["code"].as_str().unwrap().to_owned();
        let authority = reply["url"]
            .as_str()
            .unwrap()
            .strip_prefix("http://")
            .unwrap()
            .to_owned();
        assert!(authority.starts_with("127.0.0.1:"), "{authority}");
        assert_eq!(reply["listen"], format!("http://{authority}"));
        assert!(
            reply["pair_url"]
                .as_str()
                .unwrap()
                .ends_with(&format!("#pair={code}"))
        );
        (code, authority)
    }

    /// Raw HTTP exchange; returns the status and the response read so far.
    fn http(authority: &str, request: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(authority).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => response.extend_from_slice(&buf[..n]),
            }
            // A 101 keeps the socket open: stop at the end of the head.
            let text = String::from_utf8_lossy(&response);
            if text.starts_with("HTTP/1.1 101") && text.contains("\r\n\r\n") {
                break;
            }
        }
        let response = String::from_utf8_lossy(&response).into_owned();
        let status = response
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or(0);
        (status, response)
    }

    fn redeem(authority: &str, host: &str, code: &str) -> (u16, Value) {
        let body = format!(r#"{{"code":"{code}","label":"client"}}"#);
        let (status, response) = http(
            authority,
            &format!(
                "POST /pair HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        let json = response
            .split_once("\r\n\r\n")
            .and_then(|(_, body)| serde_json::from_str(body).ok())
            .unwrap_or(Value::Null);
        (status, json)
    }

    fn pair(daemon: &TestDaemon, label: &str, scope: &str) -> (String, String) {
        let (code, authority) = issue(daemon, label, scope);
        let (status, reply) = redeem(&authority, &authority, &code);
        assert_eq!(status, 200, "{reply}");
        (reply["token"].as_str().unwrap().to_owned(), authority)
    }

    fn upgrade(authority: &str, target: &str, host: &str, extra: &str) -> u16 {
        http(
            authority,
            &format!(
                "GET {target} HTTP/1.1\r\nHost: {host}\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Key: {KEY}\r\n\
                 Sec-WebSocket-Version: 13\r\n{extra}\r\n"
            ),
        )
        .0
    }

    fn attach(authority: &str, token: &str) -> WebSocket<Stream> {
        let endpoint = Endpoint::Remote {
            url: transport::RemoteUrl::parse(&format!("ws://{authority}")).unwrap(),
            token: token.to_owned(),
        };
        let (socket, _) = transport::open_client(endpoint.connect().unwrap(), &endpoint).unwrap();
        socket.get_ref().set_read_timeout(Some(TIMEOUT)).unwrap();
        socket
    }

    #[test]
    fn non_loopback_listen_address_is_refused_before_binding() {
        for listen in ["0.0.0.0:0", "[::]:0", "192.168.1.20:7878"] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = Config::default();
            cfg.server.listen = Some(listen.into());
            let socket = dir.path().join("test.sock");
            let error = serve_at(
                cfg,
                "test".into(),
                socket.clone(),
                Some(dir.path().join("devices.toml")),
                None,
                dir.path().join("config.toml"),
            )
            .unwrap_err();
            assert!(error.to_string().contains("loopback"), "{listen}: {error}");
            assert!(!socket.exists());
        }
    }

    #[test]
    fn upgrade_rejects_missing_tokens_bad_origin_and_bad_host() {
        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "laptop", "full");
        let port = authority.rsplit(':').next().unwrap();
        let bearer = format!("Authorization: Bearer {token}\r\n");

        assert_eq!(upgrade(&authority, "/", &authority, ""), 401);
        assert_eq!(
            upgrade(
                &authority,
                "/",
                &authority,
                "Authorization: Bearer nope\r\n"
            ),
            401
        );
        // Well formed, but not a paired device.
        let unknown = format!("Authorization: Bearer {}\r\n", "A".repeat(43));
        assert_eq!(upgrade(&authority, "/", &authority, &unknown), 401);
        // A browser origin without credentials still needs an allowed origin.
        assert_eq!(
            upgrade(&authority, "/", &authority, "Origin: https://evil.test\r\n"),
            403
        );
        assert_eq!(
            upgrade(
                &authority,
                "/",
                &authority,
                &format!("{bearer}Origin: https://evil.test\r\n")
            ),
            403
        );
        assert_eq!(upgrade(&authority, "/", "evil.test", &bearer), 403);
        assert_eq!(
            upgrade(&authority, "/", &format!("evil.test:{port}"), &bearer),
            403,
            "DNS rebinding Host"
        );
        assert_eq!(upgrade(&authority, "/", &authority, &bearer), 101);
        assert_eq!(
            upgrade(&authority, "/", &format!("localhost:{port}"), &bearer),
            101
        );
        assert_eq!(
            upgrade(
                &authority,
                "/",
                &authority,
                &format!("{bearer}Origin: http://{authority}\r\n")
            ),
            101
        );
        assert_eq!(
            upgrade(
                &authority,
                "/",
                &authority,
                &format!("Cookie: perch_token={token}\r\nOrigin: http://{authority}\r\n")
            ),
            101
        );
    }

    #[test]
    fn query_string_token_is_ignored() {
        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "laptop", "full");
        for target in [
            format!("/?token={token}"),
            format!("/?access_token={token}"),
            format!("/?perch_token={token}"),
        ] {
            assert_eq!(
                upgrade(&authority, &target, &authority, ""),
                401,
                "{target}"
            );
        }
    }

    #[test]
    fn pairing_code_is_single_use_host_checked_and_burned_after_misses() {
        let daemon = TestDaemon::start_tcp();
        let (code, authority) = issue(&daemon, "phone", "view");
        assert_eq!(redeem(&authority, "evil.test", &code).0, 403);
        let (status, reply) = redeem(&authority, &authority, &code);
        assert_eq!(status, 200);
        assert_eq!(reply["device"]["label"], "phone", "issuer label wins");
        assert_eq!(reply["device"]["scope"], "view");
        assert_eq!(redeem(&authority, &authority, &code).0, 401);

        let devices = daemon.socket.with_file_name("devices.toml");
        let stored = std::fs::read_to_string(&devices).unwrap();
        assert!(!stored.contains(reply["token"].as_str().unwrap()));
        assert_eq!(
            devices.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        let listed = daemon.legacy(r#"{"op":"devices"}"#);
        assert_eq!(listed["devices"][0]["label"], "phone");
        assert!(!listed.to_string().contains("token"));

        // Junk while no code is outstanding does not block the next code.
        for _ in 0..10 {
            assert_eq!(redeem(&authority, &authority, "WRONGCOD").0, 401);
        }
        let (code, _) = issue(&daemon, "late", "full");
        for _ in 0..4 {
            assert_eq!(redeem(&authority, &authority, "WRONGCOD").0, 401);
        }
        assert_eq!(redeem(&authority, &authority, &code).0, 200);

        // Five wrong guesses at one code invalidate it, with a clear message.
        let (code, _) = issue(&daemon, "late", "full");
        for _ in 0..4 {
            assert_eq!(redeem(&authority, &authority, "WRONGCOD").0, 401);
        }
        for guess in ["WRONGCOD", code.as_str()] {
            let (status, reply) = redeem(&authority, &authority, guess);
            assert_eq!(status, 401);
            assert!(
                reply["error"].as_str().unwrap().contains("issue a new one"),
                "{reply}"
            );
        }
        let (code, _) = issue(&daemon, "late", "full");
        assert_eq!(redeem(&authority, &authority, &code).0, 200);
    }

    #[test]
    fn view_scope_receives_output_but_cannot_send_input_or_commands() {
        let daemon = TestDaemon::start_tcp();
        let pane = daemon.legacy(
            r#"{"op":"spawn","command":"/bin/sh -c 'stty -echo; printf ready; read -r line; printf got:$line; exec sleep 30'"}"#,
        )["pane"]["id"]
            .as_u64()
            .unwrap() as PaneId;
        daemon.screen_contains(pane, "ready");

        let (view_token, authority) = pair(&daemon, "viewer", "view");
        let mut view = attach(&authority, &view_token);
        subscribe(&mut view, pane, None);
        let (_, screen) = receive_snapshot(&mut view, pane);
        assert!(String::from_utf8_lossy(&screen).contains("ready"));

        let send = |socket: &mut WebSocket<Stream>, message: ClientMsg| {
            socket
                .send(transport::encode_client(&message).unwrap())
                .unwrap();
        };
        send(
            &mut view,
            ClientMsg::Input {
                pane,
                bytes: b"view\r".to_vec(),
            },
        );
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no matching message");
            if let ServerMsg::Error { message } = receive(&mut view) {
                assert!(message.contains("view-only"), "{message}");
                break;
            }
        }
        send(
            &mut view,
            ClientMsg::Cmd {
                id: 7,
                command: Command::Close { pane },
            },
        );
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no matching message");
            if let ServerMsg::Reply { id, result } = receive(&mut view) {
                assert_eq!(id, 7);
                assert!(result.unwrap_err().contains("view-only"));
                break;
            }
        }
        send(
            &mut view,
            ClientMsg::Request {
                id: 8,
                req: Request::Spawn(Default::default()),
            },
        );
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no matching message");
            if let ServerMsg::Reply { id, result } = receive(&mut view) {
                assert_eq!(id, 8);
                assert!(result.is_err());
                break;
            }
        }
        send(
            &mut view,
            ClientMsg::ResizeReport(ResizeReport {
                ws: pane,
                area: Area {
                    width: 20,
                    height: 5,
                },
                panes: vec![PaneSize {
                    id: pane,
                    rows: 5,
                    cols: 20,
                }],
            }),
        );
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no matching message");
            if let ServerMsg::Error { message } = receive(&mut view) {
                assert!(message.contains("view-only"), "{message}");
                break;
            }
        }
        thread::sleep(Duration::from_millis(300));
        let listed = daemon.legacy(r#"{"op":"list"}"#);
        assert_eq!(listed["panes"].as_array().unwrap().len(), 1);
        let screen = daemon.legacy(&format!(r#"{{"op":"read","pane":{pane}}}"#));
        assert!(!screen["screen"].as_str().unwrap().contains("got:"));

        // A full device can type, and the view client sees the output.
        let (full_token, _) = pair(&daemon, "laptop", "full");
        let mut full = attach(&authority, &full_token);
        send(
            &mut full,
            ClientMsg::Input {
                pane,
                bytes: b"full\r".to_vec(),
            },
        );
        daemon.screen_contains(pane, "got:full");
        let deadline = Instant::now() + TIMEOUT;
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("got:full") {
            assert!(Instant::now() < deadline, "view client saw no output");
            if let ServerMsg::Output { bytes, .. } = receive(&mut view) {
                seen.extend(bytes);
            }
        }
    }

    #[test]
    fn browser_origin_may_authenticate_in_hello_only_with_a_valid_token() {
        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "browser", "full");
        let connect = |hello_token: Option<&str>| {
            let mut request = format!("ws://{authority}/").into_client_request().unwrap();
            request
                .headers_mut()
                .insert("origin", format!("http://{authority}").parse().unwrap());
            let stream = TcpStream::connect(&authority).unwrap();
            stream.set_read_timeout(Some(TIMEOUT)).unwrap();
            let (mut socket, _) = tungstenite::client(request, stream).unwrap();
            socket
                .send(
                    transport::encode_client(&ClientMsg::Hello {
                        proto: PROTOCOL_VERSION,
                        kind: "web".into(),
                        name: "test".into(),
                        token: hello_token.map(str::to_owned),
                    })
                    .unwrap(),
                )
                .unwrap();
            socket
        };
        let mut ok = connect(Some(&token));
        assert!(matches!(receive(&mut ok), ServerMsg::Welcome { .. }));

        let mut denied = connect(None);
        assert!(matches!(
            receive(&mut denied),
            ServerMsg::Error { message } if message.starts_with("401")
        ));
        let close = loop {
            match denied.read() {
                Ok(Message::Close(frame)) => break frame,
                Ok(_) => {}
                Err(error) => panic!("expected a close frame: {error}"),
            }
        };
        assert_eq!(u16::from(close.unwrap().code), 4401);
    }

    #[test]
    fn revoking_a_device_drops_its_live_connection() {
        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "laptop", "full");
        let (phone_token, _) = pair(&daemon, "phone", "full");
        let mut socket = attach(&authority, &token);
        let mut phone = attach(&authority, &phone_token);
        assert!(matches!(receive(&mut socket), ServerMsg::State { .. }));
        assert!(matches!(receive(&mut phone), ServerMsg::State { .. }));

        let reply = daemon.legacy(r#"{"op":"revoke","device":"laptop"}"#);
        assert_eq!(reply["ok"], true, "{reply}");
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "revoked connection stayed open");
            match socket.read() {
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let bearer = format!("Authorization: Bearer {token}\r\n");
        assert_eq!(upgrade(&authority, "/", &authority, &bearer), 401);
        let listed = daemon.legacy(r#"{"op":"devices"}"#);
        assert_eq!(listed["devices"].as_array().unwrap().len(), 1);
        assert_eq!(listed["devices"][0]["label"], "phone");

        // The other device stays attached.
        phone
            .send(
                transport::encode_client(&ClientMsg::Request {
                    id: 3,
                    req: Request::List,
                })
                .unwrap(),
            )
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no matching message");
            if let ServerMsg::Reply { id: 3, result } = receive(&mut phone) {
                assert!(result.is_ok());
                break;
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn descends_from_pane_walks_parents_and_sessions() {
        use super::listen::descends_from_pane;
        use std::process::{Command, Stdio};

        // sh -> sleep: the sleep is a descendant of the sh "pane".
        let mut shell = Command::new("sh")
            .args(["-c", "sleep 30 & echo $!; wait"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(shell.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let sleep: u32 = line.trim().parse().unwrap();
        let pane = shell.id();
        assert!(descends_from_pane(sleep, &[pane], None));
        assert!(descends_from_pane(pane, &[pane], None));
        assert!(!descends_from_pane(std::process::id(), &[pane], None));
        assert!(!descends_from_pane(sleep, &[], None));
        // Anything the daemon started counts, even with no pane left (#68);
        // the daemon itself does not.
        let daemon = Some(std::process::id());
        assert!(descends_from_pane(sleep, &[], daemon));
        assert!(descends_from_pane(pane, &[], daemon));
        assert!(!descends_from_pane(std::process::id(), &[], daemon));
        // A process that is gone counts as inside: fail closed.
        assert!(descends_from_pane(u32::MAX - 1, &[pane], None));
        let _ = Command::new("kill").arg(sleep.to_string()).status();
        let _ = shell.wait();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn pairing_is_refused_from_inside_a_pane() {
        let daemon = TestDaemon::start_tcp();
        let dir = daemon.socket.parent().unwrap();
        let script = dir.join("pair.py");
        let out = dir.join("pair.out");
        std::fs::write(
            &script,
            r#"import socket, sys
with open(sys.argv[2], "w") as out:
    for line in ['{"op":"pair","label":"agent"}', '{"op":"revoke","device":"x"}', '{"op":"devices"}']:
        s = socket.socket(socket.AF_UNIX)
        s.connect(sys.argv[1])
        s.sendall(line.encode() + b"\n")
        out.write(s.makefile().readline())
    out.write("end\n")
"#,
        )
        .unwrap();
        // Run it in a pane through a shell, so the requester is a grandchild.
        let command = format!(
            "sh -c 'python3 -I \"{}\" \"{}\" \"{}\"; exec sleep 30'",
            script.display(),
            daemon.socket.display(),
            out.display()
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());
        let deadline = Instant::now() + TIMEOUT;
        let replies = loop {
            if let Ok(text) = std::fs::read_to_string(&out)
                && text.ends_with("end\n")
            {
                break text;
            }
            assert!(Instant::now() < deadline, "pane did not finish");
            thread::sleep(Duration::from_millis(20));
        };
        let replies: Vec<Value> = replies
            .lines()
            .take(3)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for refused in &replies[..2] {
            assert_eq!(refused["ok"], false, "{refused}");
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("Run perch pair from a shell outside perch"),
                "{refused}"
            );
        }
        assert_eq!(replies[2]["ok"], true, "devices ls stays allowed");

        // The same request from outside any pane still pairs.
        let (token, authority) = pair(&daemon, "outside", "full");
        let mut socket = attach(&authority, &token);
        assert_eq!(request(&mut socket, 1, Request::Devices)["ok"], true);
    }

    #[test]
    fn history_export_search_and_purge_are_refused_from_inside_a_pane() {
        let daemon = TestDaemon::start(Config::default());
        let dir = daemon.socket.parent().unwrap();
        let script = dir.join("purge.py");
        let out = dir.join("purge.out");
        std::fs::write(
            &script,
            r#"import socket, sys
with open(sys.argv[2], "w") as out:
    for request in [b'{"op":"agents_purge","all":true}\n', b'{"op":"search","query":"anything"}\n', b'{"op":"history_export"}\n']:
        s = socket.socket(socket.AF_UNIX)
        s.connect(sys.argv[1])
        s.sendall(request)
        out.write(s.makefile().readline())
    out.write("end\n")
"#,
        )
        .unwrap();
        let command = format!(
            "sh -c 'python3 -I \"{}\" \"{}\" \"{}\"; exec sleep 30'",
            script.display(),
            daemon.socket.display(),
            out.display()
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());
        let deadline = Instant::now() + TIMEOUT;
        let reply = loop {
            if let Ok(text) = std::fs::read_to_string(&out)
                && text.ends_with("end\n")
            {
                break text;
            }
            assert!(Instant::now() < deadline, "pane did not finish");
            thread::sleep(Duration::from_millis(20));
        };
        let replies: Vec<Value> = reply
            .lines()
            .take(3)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 3, "{reply}");
        for refused in &replies {
            assert_eq!(refused["ok"], false, "{refused}");
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("inside a perch pane"),
                "{refused}"
            );
        }
        // From outside, the same requests purge and reach the search (no
        // store in the test daemon).
        let reply = daemon.legacy(r#"{"op":"agents_purge","all":true}"#);
        assert_eq!(reply["ok"], true, "{reply}");
        let reply = daemon.legacy(r#"{"op":"search","query":"anything"}"#);
        assert!(
            !reply["error"]
                .as_str()
                .unwrap_or_default()
                .contains("inside a perch pane"),
            "{reply}"
        );
    }

    /// A minimal WebSocket client in Python: hello, then each message, and
    /// the `reply`/`error` each one got, one JSON line per message.
    const WS_PY: &str = r#"import base64, json, os, socket, struct, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.sendall(b"GET / HTTP/1.1\r\nHost: perch\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
          b"Sec-WebSocket-Key: " + base64.b64encode(os.urandom(16)) + b"\r\nSec-WebSocket-Version: 13\r\n\r\n")
f = s.makefile("rb")
while f.readline() not in (b"\r\n", b""):
    pass
def send(obj):
    data = json.dumps(obj).encode()
    mask = os.urandom(4)
    head = bytes([0x81])
    if len(data) < 126:
        head += bytes([0x80 | len(data)])
    else:
        head += bytes([0x80 | 126]) + struct.pack(">H", len(data))
    s.sendall(head + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))
def recv():
    while True:
        b0, b1 = f.read(2)
        n = b1 & 0x7F
        if n == 126:
            n = struct.unpack(">H", f.read(2))[0]
        elif n == 127:
            n = struct.unpack(">Q", f.read(8))[0]
        data = f.read(n)
        if b0 & 0x0F == 1:
            return json.loads(data)
send({"t": "hello", "proto": int(sys.argv[3]), "kind": "test", "name": "inside"})
with open(sys.argv[2], "w") as out:
    for line in sys.argv[4:]:
        send(json.loads(line))
        while True:
            m = recv()
            if m["t"] in ("reply", "error"):
                out.write(json.dumps(m) + "\n")
                break
    out.write("end\n")
"#;

    #[cfg(target_os = "linux")]
    #[test]
    fn agent_control_is_refused_from_inside_a_pane() {
        let daemon = TestDaemon::start(Config::default());
        let dir = daemon.socket.parent().unwrap();
        let script = dir.join("ws.py");
        let out = dir.join("ws.out");
        std::fs::write(&script, WS_PY).unwrap();
        let answer = json!({"t": "cmd", "id": 1, "op": "agent_answer", "pane": 999,
            "request_id": "req-1", "decision": "allow"});
        let new_agent = json!({"t": "cmd", "id": 2, "op": "new_agent",
            "area": {"width": 80, "height": 24}});
        let config = json!({"t": "config_set", "cfg": Config::default()});
        let purge = json!({"t": "request", "id": 4, "req": {"op": "agents_purge", "all": true}});
        let search = json!({"t": "request", "id": 5, "req": {"op": "search", "query": "x"}});
        let quote = |v: &Value| format!("'{v}'");
        let command = format!(
            "sh -c 'python3 -I \"{}\" \"{}\" \"{}\" {} {} {} {} {} {}; exec sleep 30'",
            script.display(),
            daemon.socket.display(),
            out.display(),
            PROTOCOL_VERSION,
            quote(&answer).replace('\'', "'\\''"),
            quote(&new_agent).replace('\'', "'\\''"),
            quote(&config).replace('\'', "'\\''"),
            quote(&purge).replace('\'', "'\\''"),
            quote(&search).replace('\'', "'\\''"),
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());
        let deadline = Instant::now() + TIMEOUT;
        let replies = loop {
            if let Ok(text) = std::fs::read_to_string(&out)
                && text.ends_with("end\n")
            {
                break text;
            }
            assert!(Instant::now() < deadline, "pane did not finish");
            thread::sleep(Duration::from_millis(20));
        };
        let replies: Vec<Value> = replies
            .lines()
            .take(5)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 5, "{replies:?}");
        for refused in &replies[..2] {
            let error = refused["result"]["Err"].as_str().unwrap_or_default();
            assert!(error.contains("inside a perch pane"), "{refused}");
        }
        assert_eq!(replies[2]["t"], "error");
        assert!(
            replies[2]["message"]
                .as_str()
                .unwrap()
                .contains("inside a perch pane")
        );
        for refused in &replies[3..5] {
            let refused = &refused["result"]["Ok"];
            assert_eq!(refused["ok"], false, "{refused}");
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .contains("inside a perch pane"),
                "{refused}"
            );
        }

        // The same answer from outside any pane reaches the pane check.
        let mut socket = daemon.connect();
        socket
            .send(
                transport::encode_client(&ClientMsg::Cmd {
                    id: 1,
                    command: serde_json::from_value(answer).unwrap(),
                })
                .unwrap(),
            )
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no reply");
            if let ServerMsg::Reply { id: 1, result } = receive(&mut socket) {
                assert_eq!(result.unwrap_err(), "no pane 999");
                break;
            }
        }
    }

    /// Wait for a pane's script to write `end`, then its JSON lines.
    fn pane_replies(out: &Path, take: usize) -> Vec<Value> {
        let deadline = Instant::now() + TIMEOUT;
        let text = loop {
            if let Ok(text) = std::fs::read_to_string(out)
                && text.ends_with("end\n")
            {
                break text;
            }
            assert!(Instant::now() < deadline, "pane did not finish");
            thread::sleep(Duration::from_millis(20));
        };
        text.lines()
            .take(take)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// #62: no process inside a pane may pick or change a permission mode,
    /// over the WebSocket or the legacy socket, and view devices can't either.
    #[cfg(target_os = "linux")]
    #[test]
    fn permission_modes_cannot_be_changed_from_inside_a_pane_or_with_a_view_token() {
        let daemon = TestDaemon::start_tcp();
        let dir = daemon.socket.parent().unwrap();
        let quote = |v: &Value| format!("'{v}'").replace('\'', "'\\''");

        // WebSocket on the local socket, from a pane.
        let script = dir.join("ws.py");
        let out = dir.join("ws.out");
        std::fs::write(&script, WS_PY).unwrap();
        let set_mode = json!({"t": "cmd", "id": 1, "op": "agent_set_mode", "pane": 999,
            "mode": "bypassPermissions", "confirm_bypass": true});
        let auto = json!({"t": "cmd", "id": 2, "op": "agent_set_mode", "pane": 999,
            "mode": "auto"});
        let new_agent = json!({"t": "cmd", "id": 3, "op": "new_agent",
            "area": {"width": 80, "height": 24}, "permission_mode": "bypassPermissions",
            "confirm_bypass": true});
        let command = format!(
            "sh -c 'python3 -I \"{}\" \"{}\" \"{}\" {} {} {} {}; exec sleep 30'",
            script.display(),
            daemon.socket.display(),
            out.display(),
            PROTOCOL_VERSION,
            quote(&set_mode),
            quote(&auto),
            quote(&new_agent),
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());
        let replies = pane_replies(&out, 3);
        assert_eq!(replies.len(), 3, "{replies:?}");
        for refused in &replies {
            let error = refused["result"]["Err"].as_str().unwrap_or_default();
            assert!(error.contains("inside a perch pane"), "{refused}");
        }

        // The legacy socket, from a pane: it has no mode request at all, and
        // a spawn can't carry a mode.
        let script = dir.join("legacy.py");
        let out = dir.join("legacy.out");
        std::fs::write(
            &script,
            r#"import socket, sys
with open(sys.argv[2], "w") as out:
    for request in [b'{"op":"agent_set_mode","pane":1,"mode":"bypassPermissions","confirm_bypass":true}\n',
                    b'{"op":"set_mode","pane":1,"mode":"auto"}\n']:
        s = socket.socket(socket.AF_UNIX)
        s.connect(sys.argv[1])
        s.sendall(request)
        out.write(s.makefile().readline())
    out.write("end\n")
"#,
        )
        .unwrap();
        let command = format!(
            "sh -c 'python3 -I \"{}\" \"{}\" \"{}\"; exec sleep 30'",
            script.display(),
            daemon.socket.display(),
            out.display()
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());
        let replies = pane_replies(&out, 2);
        assert_eq!(replies.len(), 2, "{replies:?}");
        for refused in &replies {
            assert_eq!(refused["ok"], false, "{refused}");
            assert!(
                refused["error"].as_str().unwrap().contains("bad request"),
                "{refused}"
            );
        }

        // A view device: refused before the daemon looks at the pane.
        let (view_token, authority) = pair(&daemon, "viewer", "view");
        let mut view = attach(&authority, &view_token);
        // From outside every pane with full scope, the same command reaches
        // the pane check.
        let (full_token, _) = pair(&daemon, "laptop", "full");
        let mut full = attach(&authority, &full_token);
        for (socket, expect) in [(&mut view, "view-only device"), (&mut full, "no pane 999")] {
            socket
                .send(
                    transport::encode_client(&ClientMsg::Cmd {
                        id: 9,
                        command: serde_json::from_value(set_mode.clone()).unwrap(),
                    })
                    .unwrap(),
                )
                .unwrap();
            let deadline = Instant::now() + TIMEOUT;
            loop {
                assert!(Instant::now() < deadline, "no reply");
                if let ServerMsg::Reply { id: 9, result } = receive(socket) {
                    let error = result.unwrap_err();
                    assert!(error.contains(expect), "{error}");
                    break;
                }
            }
        }
    }

    /// Leave the pane's process tree like a daemon does: fork, `setsid` in the
    /// child, fork again, and let the middle exit. The grandchild writes its new
    /// parent and session to argv[1], then runs argv[2:].
    const DETACH_PY: &str = r#"import os, sys, time
middle = os.fork()
if middle == 0:
    os.setsid()
    me = os.getpid()
    if os.fork() == 0:
        while os.getppid() == me:
            time.sleep(0.01)
        with open(sys.argv[1], "w") as f:
            f.write("%d %d\n" % (os.getppid(), os.getsid(0)))
        os.execvp(sys.argv[2], sys.argv[2:])
    os._exit(0)
os.waitpid(middle, 0)
"#;

    /// #68: a process that detaches from its pane with `setsid` and a double
    /// fork is still inside it, on the legacy socket and the WebSocket.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_detaches_from_a_pane_is_still_inside_it() {
        let daemon = TestDaemon::start_tcp();
        let dir = daemon.socket.parent().unwrap();
        let quote = |v: &Value| format!("'{v}'").replace('\'', "'\\''");
        let detach = dir.join("detach.py");
        std::fs::write(&detach, DETACH_PY).unwrap();
        let legacy = dir.join("legacy.py");
        std::fs::write(
            &legacy,
            r#"import socket, sys
with open(sys.argv[2], "w") as out:
    for request in [b'{"op":"pair","label":"agent"}\n', b'{"op":"agents_purge","all":true}\n',
                    b'{"op":"search","query":"anything"}\n', b'{"op":"history_export"}\n']:
        s = socket.socket(socket.AF_UNIX)
        s.connect(sys.argv[1])
        s.sendall(request)
        out.write(s.makefile().readline())
        out.flush()
    out.write("end\n")
"#,
        )
        .unwrap();
        let ws = dir.join("ws.py");
        std::fs::write(&ws, WS_PY).unwrap();
        let set_mode = json!({"t": "cmd", "id": 1, "op": "agent_set_mode", "pane": 999,
            "mode": "bypassPermissions", "confirm_bypass": true});
        let answer = json!({"t": "cmd", "id": 2, "op": "agent_answer", "pane": 999,
            "request_id": "req-1", "decision": "allow"});
        let new_agent = json!({"t": "cmd", "id": 3, "op": "new_agent",
            "area": {"width": 80, "height": 24}});
        let config = json!({"t": "config_set", "cfg": Config::default()});
        let (legacy_out, legacy_parent) = (dir.join("legacy.out"), dir.join("legacy.parent"));
        let (ws_out, ws_parent) = (dir.join("ws.out"), dir.join("ws.parent"));
        let command = format!(
            "sh -c 'python3 -I \"{detach}\" \"{}\" python3 -I \"{}\" \"{sock}\" \"{}\"; \
             python3 -I \"{detach}\" \"{}\" python3 -I \"{}\" \"{sock}\" \"{}\" {} {} {} {} {}; \
             exec sleep 30'",
            legacy_parent.display(),
            legacy.display(),
            legacy_out.display(),
            ws_parent.display(),
            ws.display(),
            ws_out.display(),
            PROTOCOL_VERSION,
            quote(&set_mode),
            quote(&answer),
            quote(&new_agent),
            quote(&config),
            detach = detach.display(),
            sock = daemon.socket.display(),
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());

        let legacy_replies = pane_replies(&legacy_out, 4);
        let ws_replies = pane_replies(&ws_out, 4);
        // Both left the pane's session and were reparented: to the daemon,
        // its child subreaper.
        for parent in [&legacy_parent, &ws_parent] {
            let text = std::fs::read_to_string(parent).unwrap();
            let (ppid, _session) = text.trim().split_once(' ').unwrap();
            assert_eq!(ppid, std::process::id().to_string(), "{text}");
        }
        assert_eq!(legacy_replies.len(), 4, "{legacy_replies:?}");
        for refused in &legacy_replies {
            assert_eq!(refused["ok"], false, "{refused}");
            let error = refused["error"].as_str().unwrap();
            assert!(error.contains("inside a perch pane"), "{refused}");
        }
        assert_eq!(ws_replies.len(), 4, "{ws_replies:?}");
        for refused in &ws_replies[..3] {
            let error = refused["result"]["Err"].as_str().unwrap_or_default();
            assert!(error.contains("inside a perch pane"), "{refused}");
        }
        assert_eq!(ws_replies[3]["t"], "error");
        let error = ws_replies[3]["message"].as_str().unwrap();
        assert!(error.contains("inside a perch pane"), "{error}");

        // From outside every pane the same pairing still works.
        let reply = daemon.legacy(r#"{"op":"pair","label":"outside"}"#);
        assert_eq!(reply["ok"], true, "{reply}");
    }

    /// #62: an agent in Bypass takes prompts only from outside perch's panes.
    /// A pane's legacy `send` (what `perch send` and the MCP tool use), its
    /// WebSocket `send` request and its `agent_prompt` command are refused;
    /// the same `send` from outside goes through.
    #[cfg(target_os = "linux")]
    #[test]
    fn panes_cannot_prompt_an_agent_in_bypass() {
        let daemon = TestDaemon::start_inner(
            |dir| {
                let mut cfg = Config::default();
                cfg.server.exit_when_empty = false;
                cfg.presets.push(super::agent_panes::tests::fake_preset(
                    &dir.join("fake.log"),
                ));
                cfg
            },
            false,
        );
        let dir = daemon.socket.parent().unwrap().to_path_buf();
        let log = dir.join("fake.log");
        let mut client = daemon.connect();
        let command = serde_json::from_value(json!({"op": "new_agent",
            "preset": "fake-agent", "cwd": dir, "area": {"width": 80, "height": 24},
            "permission_mode": "bypassPermissions", "confirm_bypass": true}))
        .unwrap();
        client
            .send(transport::encode_client(&ClientMsg::Cmd { id: 1, command }).unwrap())
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no reply");
            if let ServerMsg::Reply { id: 1, result } = receive(&mut client) {
                result.unwrap();
                break;
            }
        }
        let pane = daemon.legacy(r#"{"op":"list"}"#)["panes"][0]["id"]
            .as_u64()
            .unwrap();
        let logged = |key: &str| -> Vec<Value> {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter_map(|v| v.get(key).cloned())
                .collect()
        };
        let deadline = Instant::now() + TIMEOUT;
        while logged("argv").is_empty() {
            assert!(Instant::now() < deadline, "the agent did not start");
            thread::sleep(Duration::from_millis(20));
        }

        // The legacy socket from a pane, with and without a pane claim.
        let script = dir.join("send.py");
        let out = dir.join("send.out");
        std::fs::write(
            &script,
            r#"import json, socket, sys
with open(sys.argv[2], "w") as out:
    for request in [{"op": "send", "pane": int(sys.argv[3]), "text": "from a pane"}]:
        s = socket.socket(socket.AF_UNIX)
        s.connect(sys.argv[1])
        s.sendall(json.dumps(request).encode() + b"\n")
        out.write(s.makefile().readline())
    out.write("end\n")
"#,
        )
        .unwrap();
        let command = format!(
            "sh -c 'python3 -I \"{}\" \"{}\" \"{}\" {pane}; exec sleep 30'",
            script.display(),
            daemon.socket.display(),
            out.display(),
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());
        let replies = pane_replies(&out, 1);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert_eq!(replies[0]["ok"], false, "{replies:?}");
        assert!(
            replies[0]["error"]
                .as_str()
                .unwrap()
                .contains("outside perch's panes"),
            "{replies:?}"
        );

        // The WebSocket from a pane: the `send` request and `agent_prompt`.
        let script = dir.join("ws.py");
        let out = dir.join("ws.out");
        std::fs::write(&script, WS_PY).unwrap();
        let send = json!({"t": "request", "id": 1,
            "req": {"op": "send", "pane": pane, "text": "from a pane"}});
        let prompt = json!({"t": "cmd", "id": 2, "op": "agent_prompt", "pane": pane,
            "text": "from a pane"});
        let quote = |v: &Value| format!("'{v}'").replace('\'', "'\\''");
        let command = format!(
            "sh -c 'python3 -I \"{}\" \"{}\" \"{}\" {} {} {}; exec sleep 30'",
            script.display(),
            daemon.socket.display(),
            out.display(),
            PROTOCOL_VERSION,
            quote(&send),
            quote(&prompt),
        );
        daemon.legacy(&json!({"op": "spawn", "command": command}).to_string());
        let replies = pane_replies(&out, 2);
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert_eq!(replies[0]["result"]["Ok"]["ok"], false, "{replies:?}");
        for refused in [
            &replies[0]["result"]["Ok"]["error"],
            &replies[1]["result"]["Err"],
        ] {
            assert!(
                refused
                    .as_str()
                    .unwrap_or_default()
                    .contains("outside perch's panes"),
                "{replies:?}"
            );
        }

        // From outside every pane it goes through.
        let reply =
            daemon.legacy(&json!({"op": "send", "pane": pane, "text": "from outside"}).to_string());
        assert_eq!(reply["ok"], true, "{reply}");
        let deadline = Instant::now() + TIMEOUT;
        while logged("prompt").is_empty() {
            assert!(Instant::now() < deadline, "the prompt never arrived");
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(logged("prompt"), vec![json!("from outside")]);
    }

    #[test]
    fn device_requests_need_the_tcp_listener_and_the_local_socket() {
        let daemon = TestDaemon::start(Config::default());
        let reply = daemon.legacy(r#"{"op":"pair","label":"x"}"#);
        assert_eq!(reply["ok"], false);
        assert!(reply["error"].as_str().unwrap().contains("listen"));

        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "laptop", "full");
        let mut socket = attach(&authority, &token);
        socket
            .send(
                transport::encode_client(&ClientMsg::Request {
                    id: 1,
                    req: Request::Pair {
                        label: None,
                        scope: crate::auth::Scope::Full,
                    },
                })
                .unwrap(),
            )
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no matching message");
            // A full device straight on the loopback listener is a client on
            // this machine: it may pair, like Settings does (#64).
            if let ServerMsg::Reply { id: 1, result } = receive(&mut socket) {
                assert_eq!(result.unwrap()["ok"], true);
                break;
            }
        }
    }

    /// Output after `subscribe` until the first frame for `pane`: the replayed
    /// bytes, or None for a snapshot.
    fn resumed(socket: &mut WebSocket<Stream>, pane: PaneId) -> Option<(u64, Vec<u8>)> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no frame for the pane");
            match receive(socket) {
                ServerMsg::Output {
                    pane: actual,
                    offset,
                    bytes,
                } if actual == pane => return Some((offset, bytes)),
                ServerMsg::SnapshotBegin { pane: actual, .. } if actual == pane => return None,
                _ => {}
            }
        }
    }

    #[test]
    fn tcp_resume_sends_only_missing_bytes_or_a_snapshot() {
        let daemon = TestDaemon::start_tcp();
        let pane = daemon.legacy(
            r#"{"op":"spawn","command":"/bin/sh -c 'stty -echo; printf first; read -r line; printf second; read -r line; head -c 1100000 /dev/zero; printf last; exec sleep 30'"}"#,
        )["pane"]["id"].as_u64().unwrap() as PaneId;
        daemon.screen_contains(pane, "first");
        let (token, authority) = pair(&daemon, "laptop", "full");
        let mut before = attach(&authority, &token);
        subscribe(&mut before, pane, None);
        let (start, _) = receive_snapshot(&mut before, pane);
        // The network drops: this connection is gone, the pane keeps going.
        drop(before);
        let send = |daemon: &TestDaemon| {
            assert_eq!(
                daemon.legacy(&format!(r#"{{"op":"send","pane":{pane},"text":""}}"#))["ok"],
                true
            );
        };
        send(&daemon);
        daemon.screen_contains(pane, "firstsecond");

        // A fresh connection re-authenticates with the token and resumes.
        let mut client = attach(&authority, &token);
        subscribe(&mut client, pane, Some(start));
        assert_eq!(
            resumed(&mut client, pane),
            Some((start.offset + 6, b"second".to_vec())),
            "matching epoch and offset: only the missing bytes"
        );

        let mut client = attach(&authority, &token);
        let other_epoch = Resume {
            epoch: start.epoch + 1,
            ..start
        };
        subscribe(&mut client, pane, Some(other_epoch));
        assert_eq!(resumed(&mut client, pane), None, "epoch changed: snapshot");

        send(&daemon);
        daemon.screen_contains(pane, "firstsecondlast");
        let mut client = attach(&authority, &token);
        subscribe(&mut client, pane, Some(start));
        let (position, _) = receive_snapshot(&mut client, pane);
        assert_eq!(position.epoch, start.epoch, "ring no longer covers it");
        assert_eq!(position.offset, start.offset + 6 + 1_100_000 + 4);

        // Without the token there is no resume at all.
        let endpoint = Endpoint::Remote {
            url: transport::RemoteUrl::parse(&format!("ws://{authority}")).unwrap(),
            token: "A".repeat(43),
        };
        let Err(error) = transport::open_client(endpoint.connect().unwrap(), &endpoint) else {
            panic!("an invalid token must be refused");
        };
        assert!(
            error.downcast_ref::<transport::Rejected>().is_some(),
            "{error:#}"
        );
    }

    #[test]
    fn spawn_refuses_a_relative_folder() {
        let daemon = TestDaemon::start_tcp();
        let reply = daemon.legacy(r#"{"op":"spawn","command":"sleep 30","cwd":"src"}"#);
        assert_eq!(reply["ok"], false, "{reply}");
        assert!(reply.to_string().contains("absolute"), "{reply}");
    }

    #[test]
    fn a_subscriber_learns_who_sizes_a_pane_and_when_that_client_leaves() {
        let daemon = TestDaemon::start_tcp();
        let pane = daemon.legacy(r#"{"op":"spawn","command":"sleep 30"}"#)["pane"]["id"]
            .as_u64()
            .unwrap() as PaneId;
        let (token, authority) = pair(&daemon, "laptop", "full");
        let owner = |socket: &mut WebSocket<Stream>, want_some: bool| loop {
            if let ServerMsg::Size {
                pane: actual,
                owner,
                ..
            } = receive(socket)
                && actual == pane
                && owner.is_some() == want_some
            {
                return owner;
            }
        };
        let mut watcher = attach(&authority, &token);
        subscribe(&mut watcher, pane, None);
        receive_snapshot(&mut watcher, pane);
        assert_eq!(owner(&mut watcher, false), None);

        let mut typist = attach(&authority, &token);
        let focus = ClientMsg::Focus {
            pane,
            window_focused: true,
        };
        typist
            .send(transport::encode_client(&focus).unwrap())
            .unwrap();
        assert!(owner(&mut watcher, true).is_some());

        drop(typist);
        assert_eq!(owner(&mut watcher, false), None);
    }

    /// A loopback forwarder that can drop every connection and refuse new
    /// ones, like a network outage between the client and the daemon.
    struct Link {
        authority: String,
        up: Arc<AtomicBool>,
        open: Arc<Mutex<Vec<TcpStream>>>,
    }

    impl Link {
        fn bind() -> std::net::TcpListener {
            std::net::TcpListener::bind("127.0.0.1:0").unwrap()
        }

        fn new(listener: std::net::TcpListener, target: String) -> Self {
            let authority = listener.local_addr().unwrap().to_string();
            let up = Arc::new(AtomicBool::new(true));
            let open = Arc::new(Mutex::new(Vec::<TcpStream>::new()));
            let (accept_up, accept_open) = (Arc::clone(&up), Arc::clone(&open));
            thread::spawn(move || {
                for inbound in listener.incoming() {
                    let Ok(inbound) = inbound else { return };
                    if !accept_up.load(Ordering::SeqCst) {
                        continue; // dropped: the client sees the link fail
                    }
                    let Ok(outbound) = TcpStream::connect(&target) else {
                        continue;
                    };
                    let mut open = accept_open.lock().unwrap();
                    open.push(inbound.try_clone().unwrap());
                    open.push(outbound.try_clone().unwrap());
                    for (mut from, mut to) in [
                        (inbound.try_clone().unwrap(), outbound.try_clone().unwrap()),
                        (outbound, inbound),
                    ] {
                        thread::spawn(move || {
                            let _ = std::io::copy(&mut from, &mut to);
                            let _ = to.shutdown(Shutdown::Both);
                        });
                    }
                }
            });
            Self {
                authority,
                up,
                open,
            }
        }

        fn cut(&self) {
            self.up.store(false, Ordering::SeqCst);
            for stream in self.open.lock().unwrap().drain(..) {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }

        fn restore(&self) {
            self.up.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn tui_resumes_a_remote_pane_after_an_outage_longer_than_the_local_retry() {
        let listener = Link::bind();
        let daemon =
            TestDaemon::start_tcp_allowing(vec![listener.local_addr().unwrap().to_string()]);
        let pane = daemon.legacy(
            r#"{"op":"spawn","command":"/bin/sh -c 'stty -echo; printf start; read -r line; printf during; read -r line; printf after; exec sleep 30'"}"#,
        )["pane"]["id"].as_u64().unwrap() as PaneId;
        daemon.screen_contains(pane, "start");
        let (token, authority) = pair(&daemon, "laptop", "full");
        let link = Link::new(listener, authority);
        let endpoint = Endpoint::Remote {
            url: transport::RemoteUrl::parse(&format!("ws://{}", link.authority))
                .unwrap()
                .retrying_plain_for_tests(),
            token,
        };
        let (send, events) = transport::attach(endpoint.connect().unwrap(), endpoint).unwrap();
        let mut app = App::new(Config::default(), send);
        app.layout(ratatui::layout::Rect::new(0, 0, 100, 40));
        let deadline = Instant::now() + TIMEOUT;
        let checkpoint = loop {
            app.handle(
                events
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap(),
            );
            if let Some(position) = app.views.get(&pane).and_then(PaneView::resume)
                && position.epoch > 0
            {
                break position;
            }
        };

        link.cut();
        loop {
            let event = events.recv_timeout(TIMEOUT).unwrap();
            let reconnecting = matches!(&event, AppEvent::ServerReconnecting);
            app.handle(event);
            if reconnecting {
                break;
            }
        }
        assert!(!app.connected());
        // Output keeps coming while the client is cut off, for longer than
        // the 2s a local client would retry before giving up.
        let send_line = || {
            assert_eq!(
                daemon.legacy(&format!(r#"{{"op":"send","pane":{pane},"text":""}}"#))["ok"],
                true
            );
        };
        send_line();
        daemon.screen_contains(pane, "startduring");
        thread::sleep(transport::HANDSHAKE_TIMEOUT + Duration::from_secs(1));
        while let Ok(event) = events.try_recv() {
            assert!(
                !matches!(event, AppEvent::ServerDisconnected { .. }),
                "a remote client keeps retrying"
            );
            app.handle(event);
        }
        assert!(!app.connected());
        link.restore();

        let deadline = Instant::now() + TIMEOUT + Duration::from_secs(5);
        let mut sent_after = false;
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("client did not resume");
            match &event {
                AppEvent::Server(ServerMsg::SnapshotBegin { .. }) => {
                    panic!("a matching epoch must resume without a redraw")
                }
                AppEvent::ServerReconnected { same_daemon } => assert!(same_daemon),
                _ => {}
            }
            app.handle(event);
            let contents = app.views[&pane].parser.screen().contents();
            if contents == "startduring" && !sent_after {
                assert!(app.connected());
                sent_after = true;
                send_line();
            }
            if contents == "startduringafter" {
                assert_eq!(
                    app.views[&pane].resume(),
                    Some(Resume {
                        offset: 16,
                        ..checkpoint
                    })
                );
                break;
            }
        }
    }
    /// A browser-style upgrade (allowed Origin, no credentials) before `hello`.
    fn browser(authority: &str) -> WebSocket<Stream> {
        let mut request = format!("ws://{authority}/").into_client_request().unwrap();
        request
            .headers_mut()
            .insert("origin", format!("http://{authority}").parse().unwrap());
        let stream = TcpStream::connect(authority).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        tungstenite::client(request, Stream::from(stream))
            .unwrap()
            .0
    }

    #[test]
    fn upgrade_head_split_across_reads_reaches_the_handshake() {
        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "browser", "full");
        // Half the head, a pause, then the rest: the daemon reads the head in
        // pieces and replays all of it to the handshake.
        let head = format!(
            "GET / HTTP/1.1\r\nHost: {authority}\r\nOrigin: http://{authority}\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {KEY}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        let (first, rest) = head.as_bytes().split_at(24);
        let mut stream = TcpStream::connect(&authority).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.write_all(first).unwrap();
        thread::sleep(Duration::from_millis(150));
        stream.write_all(rest).unwrap();

        // Take the 101 byte by byte so no frame byte is consumed with it.
        let mut response = Vec::new();
        while !response.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8];
            stream.read_exact(&mut byte).unwrap();
            response.push(byte[0]);
        }
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 101"), "{response}");
        let mut socket =
            WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Client, None);
        socket
            .send(
                transport::encode_client(&ClientMsg::Hello {
                    proto: PROTOCOL_VERSION,
                    kind: "web".into(),
                    name: "test".into(),
                    token: Some(token),
                })
                .unwrap(),
            )
            .unwrap();
        assert!(matches!(receive(&mut socket), ServerMsg::Welcome { .. }));
    }

    /// Send a device request that needs a reply and return its JSON result.
    fn request(socket: &mut WebSocket<impl Read + Write>, id: u64, req: Request) -> Value {
        socket
            .send(transport::encode_client(&ClientMsg::Request { id, req }).unwrap())
            .unwrap();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            assert!(Instant::now() < deadline, "no reply {id}");
            if let ServerMsg::Reply { id: got, result } = receive(socket)
                && got == id
            {
                return result.unwrap();
            }
        }
    }

    /// The TCP stream under a `browser()` socket.
    fn tcp(stream: &Stream) -> &TcpStream {
        match stream {
            Stream::Tcp(stream) => stream,
            _ => unreachable!("browser() connects over TCP"),
        }
    }

    /// Whether the daemon has closed this connection, without blocking.
    fn peer_closed(mut stream: &TcpStream) -> bool {
        stream.set_nonblocking(true).unwrap();
        let closed = match stream.read(&mut [0u8; 256]) {
            Ok(0) => true,
            Ok(_) => false,
            Err(error) => error.kind() != std::io::ErrorKind::WouldBlock,
        };
        stream.set_nonblocking(false).unwrap();
        closed
    }

    #[test]
    fn oversized_pre_auth_frame_is_rejected_without_buffering_it() {
        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "browser", "full");

        // A masked binary frame header that announces 16 MiB, then nothing more.
        let mut socket = browser(&authority);
        let mut header = vec![0x82, 0x80 | 127];
        header.extend_from_slice(&(16u64 << 20).to_be_bytes());
        header.extend_from_slice(&[1, 2, 3, 4]);
        socket.get_mut().write_all(&header).unwrap();
        let start = Instant::now();
        while !peer_closed(tcp(socket.get_ref())) {
            // Well under the 2 s per-read timeout: the header alone is refused.
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "daemon waited for the payload"
            );
            thread::sleep(Duration::from_millis(10));
        }

        // A verified hello restores the library limits for large messages.
        let mut socket = browser(&authority);
        socket
            .send(
                transport::encode_client(&ClientMsg::Hello {
                    proto: PROTOCOL_VERSION,
                    kind: "web".into(),
                    name: "test".into(),
                    token: Some(token.clone()),
                })
                .unwrap(),
            )
            .unwrap();
        assert!(matches!(receive(&mut socket), ServerMsg::Welcome { .. }));
        let big = Request::Pair {
            label: Some("x".repeat(100 * 1024)),
            scope: crate::auth::Scope::Full,
        };
        assert_eq!(request(&mut socket, 1, big)["ok"], false);

        let mut native = attach(&authority, &token);
        let big = Request::Pair {
            label: Some("x".repeat(100 * 1024)),
            scope: crate::auth::Scope::Full,
        };
        assert_eq!(request(&mut native, 1, big)["ok"], false);
    }

    /// Assert a drip-fed connection was closed within `limit`, give or take.
    fn closed_near(elapsed: Duration, limit: Duration) {
        assert!(
            elapsed >= limit - Duration::from_millis(500)
                && elapsed <= limit + Duration::from_secs(1),
            "closed after {elapsed:?}, expected about {limit:?}"
        );
    }

    #[test]
    fn slow_pre_auth_connections_are_closed_at_the_deadline() {
        use super::listen::{HEAD_DEADLINE, PRE_AUTH_DEADLINE};

        let daemon = TestDaemon::start_tcp();
        let (_, authority) = issue(&daemon, "phone", "full");
        // Connections still sending their HTTP head get the short deadline.
        let drips = ["GET / HTTP/1.1\r\n", "POST /pair HTTP/1.1\r\n", "G"].map(|prefix| {
            let authority = authority.clone();
            thread::spawn(move || {
                let mut stream = TcpStream::connect(&authority).unwrap();
                let start = Instant::now();
                stream.write_all(prefix.as_bytes()).unwrap();
                // One byte every 200 ms keeps each read under its 2 s timeout.
                loop {
                    thread::sleep(Duration::from_millis(200));
                    if peer_closed(&stream) || stream.write_all(b"X").is_err() {
                        return start.elapsed();
                    }
                    assert!(
                        start.elapsed() < PRE_AUTH_DEADLINE * 2,
                        "{prefix:?} still open"
                    );
                }
            })
        });
        // An upgraded browser drip-feeding its `hello` gets the total deadline.
        let start = Instant::now();
        let mut socket = browser(&authority);
        let mut header = vec![0x81, 0x80 | 126];
        header.extend_from_slice(&1000u16.to_be_bytes());
        header.extend_from_slice(&[1, 2, 3, 4]);
        socket.get_mut().write_all(&header).unwrap();
        let hello = loop {
            thread::sleep(Duration::from_millis(200));
            if peer_closed(tcp(socket.get_ref())) || socket.get_mut().write_all(b"X").is_err() {
                break start.elapsed();
            }
            assert!(start.elapsed() < PRE_AUTH_DEADLINE * 2, "hello still open");
        };
        for drip in drips {
            closed_near(drip.join().unwrap(), HEAD_DEADLINE);
        }
        closed_near(hello, PRE_AUTH_DEADLINE);
    }

    #[test]
    fn unauthenticated_connections_cannot_lock_out_a_paired_device() {
        use super::listen::MAX_PRE_AUTH;

        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "laptop", "full");
        let mut live = attach(&authority, &token);
        let slow: Vec<TcpStream> = (0..MAX_PRE_AUTH + 20)
            .map(|_| {
                let mut stream = TcpStream::connect(&authority).unwrap();
                stream.write_all(b"GET / HTTP/1.1\r\n").unwrap();
                stream
            })
            .collect();
        thread::sleep(Duration::from_millis(200));

        let start = Instant::now();
        let mut fresh = attach(&authority, &token);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(request(&mut fresh, 1, Request::Devices)["ok"], true);
        assert_eq!(request(&mut live, 1, Request::Devices)["ok"], true);

        // The oldest unauthenticated connections were closed to stay in budget.
        let open = slow.iter().filter(|stream| !peer_closed(stream)).count();
        assert!(
            open < MAX_PRE_AUTH,
            "{open} unauthenticated connections open"
        );
    }

    #[test]
    fn connections_in_the_head_phase_are_evicted_before_upgraded_ones() {
        use super::listen::MAX_PRE_AUTH;

        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "browser", "full");
        // Upgraded browsers that have not sent their `hello` yet.
        let mut upgraded: Vec<_> = (0..4).map(|_| browser(&authority)).collect();
        thread::sleep(Duration::from_millis(100));
        let idle: Vec<TcpStream> = (0..MAX_PRE_AUTH * 2)
            .map(|_| {
                let mut stream = TcpStream::connect(&authority).unwrap();
                stream.write_all(b"GET / HTTP/1.1\r\n").unwrap();
                stream
            })
            .collect();
        thread::sleep(Duration::from_millis(200));

        let open = idle.iter().filter(|stream| !peer_closed(stream)).count();
        assert!(
            open <= MAX_PRE_AUTH - upgraded.len(),
            "{open} idle connections open"
        );
        for socket in &mut upgraded {
            assert!(
                !peer_closed(tcp(socket.get_ref())),
                "upgraded connection evicted"
            );
            socket
                .send(
                    transport::encode_client(&ClientMsg::Hello {
                        proto: PROTOCOL_VERSION,
                        kind: "web".into(),
                        name: "test".into(),
                        token: Some(token.clone()),
                    })
                    .unwrap(),
                )
                .unwrap();
            assert!(matches!(receive(socket), ServerMsg::Welcome { .. }));
        }
    }

    #[test]
    fn pairing_and_upgrades_finish_during_a_flood_of_idle_connections() {
        let daemon = TestDaemon::start_tcp();
        let (token, authority) = pair(&daemon, "laptop", "full");
        let stop = Arc::new(AtomicBool::new(false));
        let flood = {
            let (authority, stop) = (authority.clone(), Arc::clone(&stop));
            thread::spawn(move || {
                // About 400 connections per second, each sending nothing.
                let mut open = std::collections::VecDeque::new();
                let mut count = 0;
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(stream) = TcpStream::connect(&authority) {
                        open.push_back(stream);
                        count += 1;
                    }
                    if open.len() > 200 {
                        open.pop_front();
                    }
                    thread::sleep(Duration::from_micros(2500));
                }
                count
            })
        };
        thread::sleep(Duration::from_millis(1500));

        for round in 0..3 {
            let (code, _) = issue(&daemon, &format!("phone{round}"), "view");
            let (status, reply) = redeem(&authority, &authority, &code);
            assert_eq!(status, 200, "pairing during the flood: {reply}");
            let mut socket = attach(&authority, &token);
            assert_eq!(request(&mut socket, 1, Request::Devices)["ok"], true);
            let mut socket = browser(&authority);
            socket
                .send(
                    transport::encode_client(&ClientMsg::Hello {
                        proto: PROTOCOL_VERSION,
                        kind: "web".into(),
                        name: "test".into(),
                        token: Some(token.clone()),
                    })
                    .unwrap(),
                )
                .unwrap();
            assert!(matches!(receive(&mut socket), ServerMsg::Welcome { .. }));
            thread::sleep(Duration::from_millis(300));
        }
        stop.store(true, Ordering::Relaxed);
        let count = flood.join().unwrap();
        assert!(count > 500, "flood opened only {count} connections");
    }

    fn bearer(token: &str) -> String {
        format!("Authorization: Bearer {token}\r\n")
    }

    /// A browser that authenticates in its `hello`; returns the first reply.
    fn hello_reply(authority: &str, token: &str) -> ServerMsg {
        let mut socket = browser(authority);
        socket
            .send(
                transport::encode_client(&ClientMsg::Hello {
                    proto: PROTOCOL_VERSION,
                    kind: "web".into(),
                    name: "test".into(),
                    token: Some(token.to_owned()),
                })
                .unwrap(),
            )
            .unwrap();
        receive(&mut socket)
    }

    #[test]
    fn one_device_cannot_take_every_session_slot() {
        use super::listen::MAX_DEVICE_SESSIONS;

        let daemon = TestDaemon::start_tcp();
        let (viewer, authority) = pair(&daemon, "viewer", "view");
        let (laptop, _) = pair(&daemon, "laptop", "full");
        let held: Vec<_> = (0..MAX_DEVICE_SESSIONS)
            .map(|_| attach(&authority, &viewer))
            .collect();

        assert_eq!(upgrade(&authority, "/", &authority, &bearer(&viewer)), 503);
        assert!(matches!(
            hello_reply(&authority, &viewer),
            ServerMsg::Error { message } if message == "503: too many sessions for this device"
        ));
        let mut other = attach(&authority, &laptop);
        assert_eq!(request(&mut other, 1, Request::Devices)["ok"], true);

        // Closing sessions frees the device's budget again.
        drop(held);
        let deadline = Instant::now() + TIMEOUT;
        while upgrade(&authority, "/", &authority, &bearer(&viewer)) != 101 {
            assert!(Instant::now() < deadline, "sessions were not released");
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn view_devices_cannot_answer_agent_permission_requests() {
        let daemon = TestDaemon::start_tcp();
        let answer = |id| ClientMsg::Cmd {
            id,
            command: Command::AgentAnswer {
                pane: 1,
                request_id: "req-1".into(),
                tool_use_id: None,
                decision: crate::proto::AgentDecision::Allow,
                suggestion: None,
                message: None,
                full_view: false,
            },
        };
        let reply = |socket: &mut WebSocket<Stream>, want: u64| loop {
            if let ServerMsg::Reply { id, result } = receive(socket) {
                assert_eq!(id, want);
                return result.unwrap_err();
            }
        };
        let (view_token, authority) = pair(&daemon, "viewer", "view");
        let mut view = attach(&authority, &view_token);
        view.send(transport::encode_client(&answer(3)).unwrap())
            .unwrap();
        let refused = reply(&mut view, 3);
        assert!(refused.contains("view-only"), "{refused}");

        // A full device reaches the daemon, which checks the request itself.
        let (full_token, _) = pair(&daemon, "phone", "full");
        let mut full = attach(&authority, &full_token);
        full.send(transport::encode_client(&answer(4)).unwrap())
            .unwrap();
        let checked = reply(&mut full, 4);
        assert!(!checked.contains("view-only"), "{checked}");
    }

    #[test]
    fn search_runs_on_its_thread_for_full_devices_and_the_socket_only() {
        // A closed agent's history in the store (it is not restored as a pane).
        let daemon = TestDaemon::start_full(
            |_| {
                let mut cfg = Config::default();
                cfg.server.exit_when_empty = false;
                cfg.server.listen = Some("127.0.0.1:0".into());
                cfg
            },
            true,
            |dir| {
                std::fs::create_dir_all(dir).unwrap();
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
                let mut store = store::Store::open(&store::Store::path(dir, "test")).unwrap();
                let spec = super::super::agent::AgentSpec {
                    provider: "codex".into(),
                    program: vec!["codex".into()],
                    cwd: Some(dir.to_path_buf()),
                    env: Vec::new(),
                    model: None,
                    effort: None,
                    permission_mode: "default".into(),
                    chosen_mode: false,
                    project_settings: false,
                };
                store.add_agent("old", "codex-agent", &spec, 1);
                let body = r#"{"kind":"tool_result","tool_use_id":"t","is_error":false,"text":"token qqgamma","provider":"codex","id":1,"ts":5}"#;
                store.append(
                    "old",
                    &[store::Row {
                        id: 1,
                        ts: 5,
                        kind: "tool_result",
                        body,
                    }],
                    &[],
                    &[],
                );
                store.close_agent("old", 6);
                Some(store)
            },
        );
        let search = || {
            Request::Search(crate::proto::SearchReq {
                query: "qqgamma".into(),
                ..Default::default()
            })
        };

        // The local socket (perch search).
        let reply = daemon.legacy(r#"{"op":"search","query":"qqgamma"}"#);
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["results"][0]["agent"], "old");
        assert_eq!(reply["results"][0]["closed"], true);
        assert_eq!(reply["results"][0]["marks"], json!([[6, 13]]));

        // A full device over TCP.
        let (full_token, authority) = pair(&daemon, "laptop", "full");
        let mut full = attach(&authority, &full_token);
        let reply = request(&mut full, 7, search());
        assert_eq!(reply["results"][0]["snippet"], "token qqgamma", "{reply}");

        // A view device may watch open panes but not read history.
        let (view_token, _) = pair(&daemon, "viewer", "view");
        let mut view = attach(&authority, &view_token);
        view.send(
            transport::encode_client(&ClientMsg::Request {
                id: 8,
                req: search(),
            })
            .unwrap(),
        )
        .unwrap();
        let refused = loop {
            if let ServerMsg::Reply { id: 8, result } = receive(&mut view) {
                break result.unwrap_err();
            }
        };
        assert!(refused.contains("view-only"), "{refused}");
    }

    #[test]
    fn history_export_is_available_only_over_the_local_line_protocol() {
        let daemon = TestDaemon::start_tcp();
        let reply = daemon.legacy(r#"{"op":"history_export"}"#);
        assert_eq!(reply["error"], "agent history storage is unavailable");

        let export = || Request::HistoryExport(Default::default());
        let reply = request(&mut daemon.connect(), 1, export());
        assert_eq!(reply["error"], history::LOCAL_ONLY);

        let (token, address) = pair(&daemon, "full device", "full");
        let reply = request(&mut attach(&address, &token), 2, export());
        assert_eq!(reply["error"], history::LOCAL_ONLY);

        let (token, _) = pair(&daemon, "view device", "view");
        let mut view = attach(&address, &token);
        let message = ClientMsg::Request {
            id: 3,
            req: export(),
        };
        view.send(transport::encode_client(&message).unwrap())
            .unwrap();
        loop {
            if let ServerMsg::Reply { id: 3, result } = receive(&mut view) {
                assert!(result.unwrap_err().contains("view-only"));
                break;
            }
        }
    }

    #[test]
    fn view_devices_cannot_fill_the_slots_kept_for_full_devices() {
        use super::listen::{MAX_DEVICE_SESSIONS, MAX_TCP_SESSIONS, MAX_VIEW_SESSIONS};

        let daemon = TestDaemon::start_tcp();
        let viewers = MAX_VIEW_SESSIONS / MAX_DEVICE_SESSIONS;
        let fulls = (MAX_TCP_SESSIONS - MAX_VIEW_SESSIONS) / MAX_DEVICE_SESSIONS;
        let mut held = Vec::new();
        let mut authority = String::new();
        for index in 0..viewers {
            let (token, at) = pair(&daemon, &format!("viewer{index}"), "view");
            authority = at;
            held.extend((0..MAX_DEVICE_SESSIONS).map(|_| attach(&authority, &token)));
        }
        let (late_viewer, _) = pair(&daemon, "late viewer", "view");
        assert_eq!(
            upgrade(&authority, "/", &authority, &bearer(&late_viewer)),
            503
        );
        assert!(matches!(
            hello_reply(&authority, &late_viewer),
            ServerMsg::Error { message } if message == "503: too many view-only sessions"
        ));

        // The reserved slots are still free for full-scope devices.
        for index in 0..fulls {
            let (token, _) = pair(&daemon, &format!("laptop{index}"), "full");
            held.extend((0..MAX_DEVICE_SESSIONS).map(|_| attach(&authority, &token)));
        }
        assert_eq!(held.len(), MAX_TCP_SESSIONS);
        let (late_laptop, _) = pair(&daemon, "late laptop", "full");
        assert_eq!(
            upgrade(&authority, "/", &authority, &bearer(&late_laptop)),
            503
        );
    }

    /// `POST /pair` with extra headers. Returns the status, the head and the body.
    fn redeem_raw(authority: &str, host: &str, code: &str, extra: &str) -> (u16, String, Value) {
        let body = format!(r#"{{"code":"{code}"}}"#);
        let (status, response) = http(
            authority,
            &format!(
                "POST /pair HTTP/1.1\r\nHost: {host}\r\n{extra}Content-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        (status, head.to_owned(), serde_json::from_str(body).unwrap())
    }

    /// The value and attributes of the response's Set-Cookie header, if any.
    fn set_cookie(head: &str) -> Option<(String, String)> {
        let mut cookies = head
            .lines()
            .filter_map(|line| line.strip_prefix("Set-Cookie: "));
        let cookie = cookies.next()?;
        assert!(cookies.next().is_none(), "one cookie");
        let (pair, attributes) = cookie.split_once("; ").unwrap();
        Some((pair.to_owned(), attributes.to_owned()))
    }

    #[test]
    fn pairing_cookie_is_only_for_the_served_web_app() {
        const PUBLIC: &str = "perch.example.ts.net";
        // public_url hides the ephemeral port from `pair`, so pick one up front.
        let authority = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let listen = authority.clone();
        let daemon = TestDaemon::start_inner(
            move |_| {
                let mut cfg = Config::default();
                cfg.server.exit_when_empty = false;
                cfg.server.listen = Some(listen);
                cfg.server.public_url = Some(format!("https://{PUBLIC}"));
                cfg.server.allowed_origins = vec!["tauri://localhost".into()];
                cfg
            },
            true,
        );
        let issue = || {
            let reply = daemon.legacy(r#"{"op":"pair","scope":"full"}"#);
            assert!(reply["pair_url"].as_str().unwrap().starts_with("https://"));
            reply["code"].as_str().unwrap().to_owned()
        };

        // Native client (no Origin): token in the body, no cookie.
        let (status, head, body) = redeem_raw(&authority, &authority, &issue(), "");
        assert_eq!(status, 200, "{body}");
        assert!(body["token"].is_string());
        assert_eq!(set_cookie(&head), None);

        // A cross-origin app (Tauri) authenticates in `hello`: same as native.
        let (status, head, body) = redeem_raw(
            &authority,
            &authority,
            &issue(),
            "Origin: tauri://localhost\r\n",
        );
        assert_eq!(status, 200, "{body}");
        assert!(body["token"].is_string());
        assert_eq!(set_cookie(&head), None);

        // The web app on plain http (local): the cookie only, no token in the body.
        let origin = format!("Origin: http://{authority}\r\n");
        let (status, head, body) = redeem_raw(&authority, &authority, &issue(), &origin);
        assert_eq!(status, 200, "{body}");
        assert!(body.get("token").is_none(), "{body}");
        assert_eq!(body["device"]["scope"], "full");
        let (pair, attributes) = set_cookie(&head).unwrap();
        assert!(pair.starts_with("perch_token="));
        assert_eq!(
            attributes,
            "HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000"
        );
        let cookie = format!("Cookie: {pair}\r\n{origin}");
        assert_eq!(upgrade(&authority, "/", &authority, &cookie), 101);

        // The web app over https (tailscale serve): a Secure __Host- cookie.
        let origin = format!("Origin: https://{PUBLIC}\r\n");
        let (status, head, body) = redeem_raw(&authority, PUBLIC, &issue(), &origin);
        assert_eq!(status, 200, "{body}");
        assert!(body.get("token").is_none(), "{body}");
        let (pair, attributes) = set_cookie(&head).unwrap();
        assert!(pair.starts_with("__Host-perch_token="));
        assert_eq!(
            attributes,
            "Secure; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000"
        );
        let cookie = format!("Cookie: {pair}\r\n{origin}");
        assert_eq!(upgrade(&authority, "/", PUBLIC, &cookie), 101);
        // A cookie the browser still holds is dead once its device is revoked.
        let revoke = json!({"op": "revoke", "device": body["device"]["id"]});
        assert_eq!(daemon.legacy(&revoke.to_string())["ok"], true);
        assert_eq!(upgrade(&authority, "/", PUBLIC, &cookie), 401);

        // A disallowed origin gets nothing.
        let (status, head, body) = redeem_raw(
            &authority,
            &authority,
            &issue(),
            "Origin: https://evil.test\r\n",
        );
        assert_eq!(status, 403);
        assert!(body.get("token").is_none());
        assert_eq!(set_cookie(&head), None);
    }

    /// A plain GET with the given target, Host and extra header lines.
    fn get(authority: &str, method: &str, target: &str, host: &str, extra: &str) -> (u16, String) {
        http(
            authority,
            &format!("{method} {target} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n"),
        )
    }

    /// The value of a response header, matched case-insensitively.
    fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
        let (head, _) = response.split_once("\r\n\r\n")?;
        head.split("\r\n").skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    #[test]
    fn static_get_serves_the_web_client_with_security_headers() {
        let daemon = TestDaemon::start_tcp();
        let (_, authority) = issue(&daemon, "phone", "full");
        let port = authority.rsplit(':').next().unwrap();
        for (target, host) in [
            ("/", authority.clone()),
            ("/index.html", authority.clone()),
            ("/?from=qr", format!("localhost:{port}")),
        ] {
            let (status, response) = get(&authority, "GET", target, &host, "");
            assert_eq!(status, 200, "{target}: {response}");
            assert_eq!(
                header(&response, "content-type"),
                Some("text/html; charset=utf-8")
            );
            let csp = header(&response, "content-security-policy").unwrap();
            for directive in [
                "default-src 'none'",
                "script-src 'self';",
                "img-src 'self' data: blob:;",
                "media-src blob:;",
                "worker-src 'self';",
                "frame-ancestors 'none'",
                "base-uri 'none'",
                &format!("connect-src 'self' ws://{host} wss://{host};"),
            ] {
                assert!(csp.contains(directive), "{directive} missing from {csp}");
            }
            assert!(!csp.contains("unsafe-eval"), "{csp}");
            // `default-src 'none'` keeps every frame out but port previews
            // (#47), which run sandboxed. The desktop app's `tray_update`
            // relies on no frame in its window: its client opens previews in
            // the system browser instead.
            assert!(
                csp.contains(&format!(
                    "frame-src http://{host}/port/ https://{host}/port/"
                )),
                "{csp}"
            );
            assert!(!csp.contains("child-src"), "{csp}");
            assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
            assert_eq!(header(&response, "referrer-policy"), Some("no-referrer"));
            assert_eq!(header(&response, "x-frame-options"), Some("DENY"));
            assert_eq!(
                header(&response, crate::protocol_version::PROTOCOL_HEADER),
                Some(PROTOCOL_VERSION.to_string().as_str())
            );
            // No credentials are needed, and none are handed out.
            assert_eq!(header(&response, "set-cookie"), None);
            let (_, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(body.contains("<title>perch</title>"), "{body}");
            assert_eq!(
                header(&response, "content-length").unwrap(),
                body.len().to_string()
            );
        }

        // The served app's own origin may fetch; HEAD sends no body.
        let origin = format!("Origin: http://{authority}\r\n");
        assert_eq!(get(&authority, "GET", "/", &authority, &origin).0, 200);
        let (status, response) = get(&authority, "HEAD", "/", &authority, "");
        assert_eq!(status, 200);
        assert!(response.ends_with("\r\n\r\n"), "{response}");
        assert_ne!(header(&response, "content-length"), Some("0"));
    }

    #[test]
    fn static_get_checks_host_origin_and_paths() {
        let daemon = TestDaemon::start_tcp();
        let (code, authority) = issue(&daemon, "phone", "full");
        let port = authority.rsplit(':').next().unwrap();

        // Same Host and Origin rules as the upgrade, with security headers.
        let (status, response) = get(&authority, "GET", "/", "evil.test", "");
        assert_eq!(status, 403);
        assert!(header(&response, "content-security-policy").is_some());
        assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
        assert_eq!(
            get(&authority, "GET", "/", &format!("evil.test:{port}"), "").0,
            403,
            "DNS rebinding Host"
        );
        assert_eq!(
            http(&authority, "GET / HTTP/1.1\r\n\r\n").0,
            403,
            "missing Host"
        );
        assert_eq!(
            get(
                &authority,
                "GET",
                "/",
                &authority,
                "Origin: https://evil.test\r\n"
            )
            .0,
            403
        );

        for target in [
            "/../Cargo.toml",
            "/../../../../etc/passwd",
            "/assets/../../Cargo.toml",
            "/%2e%2e/",
            "/%2e%2e/Cargo.toml",
            "/..%2fCargo.toml",
            "/.%2e/Cargo.toml",
            "/..\\Cargo.toml",
            "//etc/passwd",
            "/.gitignore",
            "http://evil.test/",
        ] {
            let (status, response) = get(&authority, "GET", target, &authority, "");
            assert!(matches!(status, 400 | 404), "{target}: {status}");
            assert!(!response.contains("[package]"), "{target} leaked a file");
        }
        for target in ["/nope.js", "/assets/nope.js", "/src/main.rs", "/Cargo.toml"] {
            assert_eq!(
                get(&authority, "GET", target, &authority, "").0,
                404,
                "{target}"
            );
        }
        assert_eq!(get(&authority, "DELETE", "/", &authority, "").0, 405);
        // Every other method that starts with P still reaches /pair's handler.
        assert_eq!(get(&authority, "PUT", "/", &authority, "").0, 404);

        // Static traffic leaves the upgrade and pairing as they were.
        assert_eq!(upgrade(&authority, "/", &authority, ""), 401);
        assert_eq!(
            upgrade(&authority, "/", &authority, "Origin: https://evil.test\r\n"),
            403
        );
        let (status, reply) = redeem(&authority, &authority, &code);
        assert_eq!(status, 200, "{reply}");
        let token = reply["token"].as_str().unwrap();
        let bearer = format!("Authorization: Bearer {token}\r\n");
        assert_eq!(upgrade(&authority, "/", &authority, &bearer), 101);
        // A token never turns a static GET into anything else.
        let (status, response) = get(&authority, "GET", "/", &authority, &bearer);
        assert_eq!(status, 200);
        assert!(!response.contains(token));
    }

    #[test]
    fn static_get_sends_gzip_only_when_accepted() {
        let daemon = TestDaemon::start_tcp();
        let (_, authority) = issue(&daemon, "phone", "full");
        let (status, plain) = get(&authority, "GET", "/", &authority, "");
        assert_eq!(status, 200);
        assert_eq!(header(&plain, "content-encoding"), None);
        let (status, gzip) = get(
            &authority,
            "GET",
            "/",
            &authority,
            "Accept-Encoding: gzip, br\r\n",
        );
        assert_eq!(status, 200);
        // The placeholder has no .gz; a built bundle does.
        if let Some(encoding) = header(&gzip, "content-encoding") {
            assert_eq!(encoding, "gzip");
            assert_eq!(header(&gzip, "vary"), Some("Accept-Encoding"));
        }
    }
}

#[test]
fn a_pane_gets_its_base_and_lists_the_ports_its_processes_listen_on() {
    let daemon = TestDaemon::start(Config::default());
    let pane = daemon.legacy(
        r#"{"op":"spawn","command":"sh -c 'echo base=$PERCH_PREVIEW_BASE; exec python3 -c \"import socket,time; s=socket.socket(); s.bind((\\\"127.0.0.1\\\",0)); s.listen(); print(\\\"port=%d\\\" % s.getsockname()[1], flush=True); time.sleep(30)\"'"}"#,
    )["pane"]["id"]
        .as_u64()
        .unwrap();
    daemon.screen_contains(pane as PaneId, "port=");
    let screen = daemon.legacy(&format!(r#"{{"op":"read","pane":{pane}}}"#))["screen"]
        .as_str()
        .unwrap()
        .to_owned();
    let port: u16 = screen
        .split("port=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|p| p.parse().ok())
        .unwrap();
    let reply = daemon.legacy(&format!(r#"{{"op":"pane_ports","pane":{pane}}}"#));
    assert_eq!(reply["ok"], true, "{reply}");
    let base = reply["base"].as_str().unwrap();
    assert!(
        base.starts_with("/port/") && base.ends_with('/') && base.len() > 40,
        "{base}"
    );
    assert!(screen.contains(&format!("base={base}")), "{screen}");
    let ports = reply["ports"].as_array().unwrap();
    assert!(ports.iter().any(|p| p["port"] == port), "{reply}");
    // A port of the daemon's own process tree (this test) is not the pane's.
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let reply = daemon.legacy(&format!(r#"{{"op":"pane_ports","pane":{pane}}}"#));
    let other = other.local_addr().unwrap().port();
    assert!(
        !reply["ports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["port"] == other)
    );
}
