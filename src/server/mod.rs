//! Single-owner session server and its in-process transport.

mod agents;
mod session;
mod state;

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use crate::config::Config;
use crate::ipc;
use crate::layout::PaneId;
use crate::proto::{ClientMsg, Request, ServerMsg};

use state::Server;

pub enum ServerEvent {
    Client(ClientMsg),
    Output(PaneId, Vec<u8>),
    Exited(PaneId),
    Request(Request, Sender<Value>),
    #[cfg(test)]
    Screen(PaneId, Sender<String>),
}

pub struct ServerThread {
    events: Sender<ServerEvent>,
    thread: Option<JoinHandle<()>>,
    _listener: ipc::Listener,
}

impl ServerThread {
    pub fn start(cfg: Config, socket: PathBuf) -> Result<(Self, Receiver<ServerMsg>)> {
        let (events, rx) = mpsc::channel();
        let (messages, client) = mpsc::channel();
        let listener = ipc::listen(&socket, events.clone())?;
        let claude = ipc::write_claude_files(&socket, &cfg.agents).ok();
        let server_events = events.clone();
        let thread = thread::spawn(move || {
            run(
                Server::new(cfg, server_events, messages, socket, claude),
                rx,
            );
        });
        Ok((
            Self {
                events,
                thread: Some(thread),
                _listener: listener,
            },
            client,
        ))
    }

    pub fn client_sender(&self) -> impl Fn(ClientMsg) + use<> {
        let events = self.events.clone();
        move |message| {
            let _ = events.send(ServerEvent::Client(message));
        }
    }
}

impl Drop for ServerThread {
    fn drop(&mut self) {
        let _ = self.events.send(ServerEvent::Client(ClientMsg::Shutdown));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(mut server: Server, events: Receiver<ServerEvent>) {
    const TICK: Duration = Duration::from_millis(100);
    let mut next_tick = Instant::now() + TICK;
    loop {
        let now = Instant::now();
        if now >= next_tick {
            server.tick();
            next_tick = now + TICK;
        }
        match events.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
            Ok(ServerEvent::Client(message)) => match message {
                ClientMsg::Input { pane, bytes } => server.input(pane, &bytes),
                ClientMsg::ResizeReport(report) => server.resize(report),
                ClientMsg::Focus { pane, .. } => server.focus(pane),
                ClientMsg::AckRing { pane } => server.ack_ring(pane),
                ClientMsg::Cmd { id, command } => {
                    let result = server.command(command).map(|()| Value::Null);
                    server.send(ServerMsg::Reply { id, result });
                }
                ClientMsg::Request { id, req } => {
                    let response = server.request(req);
                    server.send(ServerMsg::Reply {
                        id,
                        result: Ok(response),
                    });
                }
                ClientMsg::ConfigSet { cfg } => server.update_config(*cfg),
                ClientMsg::Shutdown => break,
            },
            Ok(ServerEvent::Output(pane, bytes)) => server.output(pane, bytes),
            Ok(ServerEvent::Exited(pane)) => server.exited(pane),
            Ok(ServerEvent::Request(req, reply)) => {
                let _ = reply.send(server.request(req));
            }
            #[cfg(test)]
            Ok(ServerEvent::Screen(pane, reply)) => {
                let _ = reply.send(server.panes[&pane].parser.screen().contents());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::config::Preset;
    use crate::proto::{Area, Command, PaneSize, ResizeReport};
    use crate::view::PaneView;

    #[test]
    fn scripted_pty_output_matches_client_screen_across_resize() {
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
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("amux-test-{}-{stamp}", std::process::id()));
        let socket = dir.join("test.sock");
        let (server, client) = ServerThread::start(cfg, socket.clone()).unwrap();
        let send = server.client_sender();
        send(ClientMsg::Cmd {
            id: 1,
            command: Command::NewWorkspace {
                preset: "scripted".into(),
                cwd_from: None,
                area: Area {
                    width: 42,
                    height: 14,
                },
            },
        });

        let mut view: Option<PaneView> = None;
        let mut resize_sent = false;
        let mut input_sent = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let message = client
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            match message {
                ServerMsg::State { mut panes, .. } => {
                    let Some(meta) = panes.pop() else { continue };
                    assert_eq!(meta.id, 1);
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
                ServerMsg::Output { pane: 1, bytes } => {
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
                ServerMsg::Reply { id: 1, result } => {
                    result.unwrap();
                }
                ServerMsg::Exited { pane: 1, code: 0 } => break,
                _ => {}
            }
        }

        let (reply, screen) = mpsc::channel();
        server.events.send(ServerEvent::Screen(1, reply)).unwrap();
        let server_text = screen.recv_timeout(Duration::from_secs(2)).unwrap();
        let view = view.unwrap();
        assert_eq!(view.meta.size, (18, 30));
        assert!(server_text.contains("red"));
        assert!(server_text.contains("sec!nd"));
        assert!(server_text.contains("finished"));
        assert_eq!(server_text, view.parser.screen().contents());
        let mut ipc = UnixStream::connect(&socket).unwrap();
        ipc.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        writeln!(ipc, r#"{{"op":"read","pane":1}}"#).unwrap();
        let mut response = String::new();
        BufReader::new(ipc).read_line(&mut response).unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["ok"], true);
        assert!(response["screen"].as_str().unwrap().contains("finished"));

        drop(server);
        assert!(!socket.exists());
        std::fs::remove_dir(dir).unwrap();
    }
}
